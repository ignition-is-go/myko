//! When a node walks a peer, and what it tells a peer of itself.

use std::collections::BTreeSet;

use myko_entry::{
    Content, Delivery, Holder, NodeId, Opened, Part, PublicKey, Root, Signer, Statement,
};
use myko_journal::{Journal, JournalError, Record};
use myko_node::{End, Walk};

use super::{
    Closing, Event, Hub, LinkId, Setting, kind,
    link::{Awaited, Course, Link, Open, Running, Short, Slow, Stage},
};
use crate::frame::{Frame, Front, News, OVERHEAD, Outcome};

/// The bytes one piece of news takes at the most.
const NEWS_BYTES: usize = 160;

/// What is stored whole in these. What is held as a header alone, or in a
/// form this build does not read, is left out: nobody here can say whom it
/// is for.
fn contents(records: &[Record]) -> Vec<Content> {
    records
        .iter()
        .filter_map(|record| match record.delivery() {
            Delivery::Full(entry) => match entry.open().ok()? {
                Opened::Content(content) => Some(content),
                Opened::UnknownKind { .. } => None,
            },
            Delivery::Withheld(_) => None,
        })
        .collect()
}

impl<J: Journal, S: Signer> Hub<J, S> {
    pub(super) fn opened(&mut self, id: LinkId) -> Option<&mut Open> {
        match &mut self.links.get_mut(&id)?.stage {
            Stage::Open(open) => Some(open),
            Stage::Listening | Stage::Dialed(_) => None,
        }
    }

    /// What a peer may read of a root by what this node holds now.
    pub(super) fn reads(&self, root: &Root, peer: &PublicKey) -> Result<Vec<Part>, JournalError> {
        self.node.readable(root, peer)
    }

    pub(super) fn is_named_for(&self, root: &Root, peer: &PublicKey) -> bool {
        self.named.get(peer).is_some_and(|about| about.covers(root))
    }

    pub(super) fn is_owner_known(&self, root: &Root) -> Result<bool, JournalError> {
        Ok(self.node.owner_of(root)?.is_some())
    }

    /// Whether a peer lost what it might read, and may read nothing now.
    pub(super) fn is_out(&self, peer: &PublicKey) -> Result<bool, JournalError> {
        let mut lost = false;
        for root in self.node.roots()? {
            if !self.reads(&root, peer)?.is_empty() {
                return Ok(false);
            }
            lost |= self.node.is_withdrawn(&root, peer)?;
        }
        Ok(lost)
    }

    /// Whether this node may ask the peer about a root. An ask says which
    /// entries this node holds. So it is judged at each ask, and not by what
    /// was so when the walk began.
    fn may_ask(&self, root: &Root, peer: &PublicKey) -> Result<bool, JournalError> {
        Ok(!self.reads(root, peer)?.is_empty()
            || self.is_named_for(root, peer)
                && (!self.is_owner_known(root)?
                    || !self.node.is_withdrawn(root, peer)? && !self.is_out(peer)?))
    }

    pub(super) fn is_wanted(&self, root: &Root) -> Result<bool, JournalError> {
        Ok(self.node.wants(root)?.next().is_some())
    }

    /// Marks every root as one to walk from this peer.
    pub(super) fn walk_all_of(&mut self, peer: &PublicKey) {
        let Some(link) = self.open.get(peer).copied() else {
            return;
        };
        // NOTE(ts): a guest may be asked nothing. A list of roots for it would
        // be gone through each time something is sent to anybody.
        if !self.is_trusted(link) {
            return;
        }
        let Some(all) = self.or_stop(self.node.roots()) else {
            return;
        };
        let mut roots = Vec::new();
        for root in all {
            match self.or_stop(self.is_wanted(&root)) {
                Some(true) => roots.push(root),
                Some(false) => {}
                None => return,
            }
        }
        if let Some(open) = self.opened(link) {
            for root in roots {
                let course = open.courses.entry(root).or_default();
                course.due = true;
                course.barred = false;
            }
        }
    }

    pub(super) fn walk_everything(&mut self) {
        let peers: Vec<_> = self.open.keys().copied().collect();
        for peer in peers {
            self.walk_all_of(&peer);
        }
    }

    /// Marks the roots that were not walked for as long as the options say,
    /// and has it looked up again who may be asked, which the clock decides
    /// too.
    pub(super) fn refresh(&mut self, now: u64) {
        let every = self.options.refresh_ms;
        for link in self.links.values_mut() {
            if let Stage::Open(open) = &mut link.stage {
                for course in open.courses.values_mut() {
                    course.barred = false;
                    if now.saturating_sub(course.started) >= every {
                        course.due = true;
                    }
                }
            }
        }
    }

    /// Notes that a root changed here, and works out again who may read it.
    /// `records` is what was stored of it. It is empty when only a note was.
    pub(super) fn changed(&mut self, root: Root, records: &[Record]) {
        self.fronts.remove(&root);
        self.sures.remove(&root);
        if !records.is_empty() && !self.events.contains(&Event::Changed(root)) {
            self.events.push(Event::Changed(root));
        }
        let mut read = None;
        let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
        for (peer, link) in open {
            if let Some(course) = self.course(link, &root) {
                course.barred = false;
                let short = course.short;
                self.look_for_room(link, root, &peer, short);
            }
            let Some(parts) = self.or_stop(self.reads(&root, &peer)) else {
                return;
            };
            let is_news = if parts.is_empty() {
                false
            } else if parts.contains(&Part::All) {
                !records.is_empty()
            } else {
                let contents = read.get_or_insert_with(|| contents(records));
                let mut is_news = false;
                for one in contents {
                    let Some(is_for) = self.or_stop(self.is_for(one, &peer, &parts)) else {
                        return;
                    };
                    is_news |= is_for;
                }
                is_news || self.is_surer(link, root, &parts)
            };
            self.may_read_now(link, root, parts, is_news);
        }
    }

    /// Whether a peer that may read `parts` may read this too. Otherwise a
    /// notice of it would tell the peer of something that it may not know.
    pub(super) fn is_for(
        &self,
        content: &Content,
        peer: &PublicKey,
        parts: &[Part],
    ) -> Result<bool, JournalError> {
        let node = NodeId::of_first_key(peer);
        Ok(content.is_open_evidence() || match content {
            Content::Change(change) => parts.iter().any(
                |part| matches!(part, Part::Of(scope) if scope.covers(&change.ty, &change.subject)),
            ),
            Content::Statement(statement) => match &**statement {
                Statement::Grant(grant) => match &grant.holder {
                    Holder::Node(holder) => *holder == node,
                    Holder::Principal(principal) => {
                        let list = self.node.designated(principal)?;
                        list.is_some_and(|list| {
                            list.members().iter().any(|member| member.key == *peer)
                        })
                    }
                },
                Statement::ActsFor(acts) => acts.node == node,
                Statement::Lending(lending) => lending.node == node,
                _ => false,
            },
            _ => false,
        })
    }

    /// The parts of what a peer may read that this node lacks nothing of. A
    /// peer that asks is told which these are.
    fn sure_of(&mut self, root: Root, parts: &[Part]) -> Result<BTreeSet<Part>, JournalError> {
        let known = self.sures.entry(root).or_default();
        let within = |want: &&Part| parts.iter().any(|part| want.is_within(part));
        let mut sure = BTreeSet::new();
        for part in self.node.wants(&root)?.filter(within).chain(parts) {
            let is_sure = if let Some(is_sure) = known.get(part) {
                *is_sure
            } else {
                let is_sure = self.node.gaps(&root, part)?.is_empty();
                known.insert(part.clone(), is_sure);
                is_sure
            };
            if is_sure {
                sure.insert(part.clone());
            }
        }
        Ok(sure)
    }

    /// Whether this node is sure of more than when it last answered or told
    /// a peer that may read `parts`.
    fn is_surer(&mut self, id: LinkId, root: Root, parts: &[Part]) -> bool {
        let sure = self.sure_of(root, parts);
        let Some(sure) = self.or_stop(sure) else {
            return false;
        };
        self.opened(id).is_some_and(|open| {
            let before = open.sure.get(&root);
            sure.iter()
                .any(|part| before.is_none_or(|before| !before.contains(part)))
        })
    }

    /// Notes what a peer may read of a root now, and that it is to hear of
    /// the root when `is_news`.
    fn may_read_now(&mut self, id: LinkId, root: Root, parts: Vec<Part>, is_news: bool) {
        let is_all = parts.contains(&Part::All);
        let Some(open) = self.opened(id) else {
            return;
        };
        if parts.is_empty() {
            // NOTE(ts): what waits for the peer was made while it might read.
            // Closing drops that as well.
            if open.reads.contains_key(&root) {
                self.close(id, Closing::Withdrawn);
            }
            return;
        }
        let had = open.reads.get(&root);
        let (is_new, is_other) = (had.is_none(), had != Some(&parts));
        let is_less = had
            .into_iter()
            .flatten()
            .any(|part| !parts.iter().any(|now| part.is_within(now)));
        if is_all || is_news || is_other {
            *open.news.entry(root).or_default() |= is_news || is_other;
        }
        open.reads.insert(root, parts);
        // NOTE(ts): an answer that waits was made while the peer might read
        // more. It asks again, and is answered by what it may read now.
        if is_less
            && let Some(link) = self.links.get_mut(&id)
            && !link.recall(kind::WALK)
        {
            return self.close(id, Closing::Withdrawn);
        }
        let Some(open) = self.opened(id) else {
            return;
        };
        if is_other {
            // NOTE(ts): a peer that may read something somewhere is not shut
            // out, so it may be asked about other roots again.
            for course in open.courses.values_mut() {
                course.barred = false;
            }
        }
        if is_new {
            self.state_terms(id);
            // NOTE(ts): it may be asked now, and what it holds is news.
            if self.or_stop(self.is_wanted(&root)) == Some(true)
                && let Some(open) = self.opened(id)
            {
                open.courses.entry(root).or_default().due = true;
            }
        }
    }

    /// Looks up what the clock may have begun or ended of the rights of the
    /// peers that are connected, some at each tick.
    pub(super) fn look_again(&mut self) {
        let Some(roots) = self.or_stop(self.node.roots()) else {
            return;
        };
        // NOTE(ts): the guests are looked up besides the others, so that many
        // of them do not make the end of a right show later.
        for of_guests in [false, true] {
            let peers: Vec<_> = self
                .open
                .iter()
                .filter(|(_, link)| self.is_trusted(**link) != of_guests)
                .map(|(peer, link)| (*peer, *link))
                .collect();
            let [others, guests] = self.looked;
            let last = if of_guests { guests } else { others };
            let pairs = |after: Option<(PublicKey, Root)>| {
                peers
                    .iter()
                    .flat_map(|(peer, link)| roots.iter().map(move |root| (*peer, *root, *link)))
                    .filter(move |(peer, root, _)| Some((*peer, *root)) > after)
            };
            let most = peers
                .len()
                .saturating_mul(roots.len())
                .min(self.options.rights);
            let looked: Vec<_> = pairs(last).chain(pairs(None)).take(most).collect();
            let last = looked.last().map(|(peer, root, _)| (*peer, *root));
            self.looked = if of_guests {
                [others, last]
            } else {
                [last, guests]
            };
            for (peer, root, link) in looked {
                let Some(parts) = self.or_stop(self.reads(&root, &peer)) else {
                    return;
                };
                let is_other = self.opened(link).is_some_and(|open| {
                    open.reads.get(&root).map_or(&[][..], Vec::as_slice) != parts.as_slice()
                });
                if is_other {
                    self.may_read_now(link, root, parts, false);
                }
            }
        }
    }

    /// Notes what a peer was told by the answer to an ask of a walk.
    pub(super) fn answered_walk(&mut self, id: LinkId, root: Root) {
        let is_partial = self
            .opened(id)
            .is_some_and(|open| open.reads.values().any(|parts| !parts.contains(&Part::All)));
        if is_partial {
            self.note_sure(id, root);
        }
    }

    fn note_sure(&mut self, id: LinkId, root: Root) {
        let parts = self.opened(id).and_then(|open| open.reads.get(&root));
        let Some(parts) = parts.filter(|parts| !parts.contains(&Part::All)).cloned() else {
            return;
        };
        let sure = self.sure_of(root, &parts);
        let Some(sure) = self.or_stop(sure) else {
            return;
        };
        if let Some(open) = self.opened(id) {
            open.sure.insert(root, sure);
        }
    }

    /// How far this node is with a root. A node that copies all of it and
    /// lacks nothing has nothing to ask one with the same newest entries.
    fn front(&mut self, root: Root) -> Result<Front, JournalError> {
        if let Some(front) = self.fronts.get(&root) {
            return Ok(*front);
        }
        let front = Front {
            hash: self.node.newest_digest(&root)?,
            // NOTE(ts): a node that wants a part may hold every newest entry
            // and still not know what is in the part.
            whole: self.node.wants(&root)?.all(|part| *part == Part::All)
                && self.node.gaps(&root, &Part::All)?.is_empty(),
        };
        self.fronts.insert(root, front);
        Ok(front)
    }

    /// Sends what there is room for, on every connection.
    ///
    /// It runs each time anything is sent, so it costs little for a peer that
    /// has nothing to say or to hear.
    pub(super) fn pump(&mut self) {
        for root in std::mem::take(&mut self.noted) {
            self.changed(root, &[]);
        }
        let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
        for (peer, link) in open {
            self.tell_news(link);
            self.start_walks(link, &peer);
            if let Some(line) = self.links.get_mut(&link) {
                line.fill(link, self.options.ahead_bytes);
                self.loud.insert(link);
            }
        }
    }

    fn tell_news(&mut self, id: LinkId) {
        let most = self.options.asks;
        let Some(link) = self.links.get(&id) else {
            return;
        };
        if link.room(kind::NEWS, most) == 0 || !link.knows(kind::NEWS) {
            return;
        }
        let space = link.frame_bytes().saturating_sub(OVERHEAD);
        let fit = space.checked_div(NEWS_BYTES).unwrap_or(0).max(1);
        let Stage::Open(open) = &link.stage else {
            return;
        };
        // NOTE(ts): one at a time, so that what changes meanwhile is told of
        // together.
        let is_out = open.asked.get(kind::NEWS).is_some_and(|count| *count > 0);
        if open.news.is_empty() || is_out || self.now < open.quiet {
            return;
        }
        let roots: Vec<_> = open
            .news
            .iter()
            .take(fit)
            .map(|(root, by_entry)| (*root, *by_entry))
            .collect();
        let peer = open.key;
        let mut news = Vec::new();
        for (root, by_entry) in roots {
            // NOTE(ts): the clock may have ended the right since.
            let Some(parts) = self.or_stop(self.reads(&root, &peer)) else {
                return;
            };
            if parts.is_empty() {
                return self.close(id, Closing::Withdrawn);
            }
            let is_all = parts.contains(&Part::All);
            self.note_sure(id, root);
            let front = self.front(root);
            let Some(front) = self.or_stop(front) else {
                return;
            };
            let Some(open) = self.opened(id) else {
                return;
            };
            open.news.remove(&root);
            // NOTE(ts): a peer that lacks nothing and holds the same newest
            // entries has nothing to ask. One that was told the same before
            // has not either, unless an entry it holds as a header came in
            // whole here.
            let heard = open.heard.get(&root);
            let has_it = heard.is_some_and(|heard| heard.whole && heard.hash == front.hash)
                || !by_entry && open.told.get(&root) == Some(&front);
            open.told.insert(root, front);
            if !has_it {
                news.push(News {
                    root,
                    front: is_all.then_some(front),
                });
            }
        }
        if !news.is_empty() {
            let roots = news.iter().map(|one| one.root).collect();
            let body = News::encode_all(&news);
            self.put_ask(id, kind::NEWS, body, Awaited::News(roots));
        }
    }

    /// Tells the news again when the peer had no time for it.
    pub(super) fn take_news_answer(&mut self, id: LinkId, roots: Vec<Root>, outcome: &Outcome) {
        let (now, patience) = (self.now, self.options.patience());
        let Some(open) = self.opened(id) else {
            return;
        };
        let said = match outcome {
            Outcome::Body(_) | Outcome::Run { .. } => {
                open.refused = 0;
                return;
            }
            Outcome::Later(wait) => *wait,
            Outcome::UnknownKind | Outcome::TooLong(_) | Outcome::Over => 0,
        };
        open.refused = open.refused.saturating_add(1);
        open.quiet = now.saturating_add(patience.wait(open.refused, said));
        if matches!(outcome, Outcome::Later(_)) {
            for root in roots {
                if open.reads.contains_key(&root) {
                    open.news.insert(root, true);
                }
            }
        }
    }

    /// Takes news from a peer. It says where to look and is believed in
    /// nothing else.
    pub(super) fn hear(&mut self, id: LinkId, body: &[u8]) {
        let Ok(news) = News::decode_all(body) else {
            return self.close(id, Closing::Garbage);
        };
        for News { root, front } in news {
            // NOTE(ts): only of roots this node copies, so what a peer says
            // takes no memory here that this node did not ask for.
            match self.or_stop(self.is_wanted(&root)) {
                Some(true) => {}
                Some(false) => continue,
                None => return,
            }
            let mine = self.front(root);
            let Some(mine) = self.or_stop(mine) else {
                return;
            };
            let Some(open) = self.opened(id) else {
                return;
            };
            match front {
                Some(front) => open.heard.insert(root, front),
                None => open.heard.remove(&root),
            };
            if let Some(front) = front
                && mine.whole
                && mine.hash == front.hash
            {
                continue;
            }
            open.courses.entry(root).or_default().due = true;
        }
    }

    fn start_walks(&mut self, id: LinkId, peer: &PublicKey) {
        let (most, now) = (self.options.asks, self.now);
        loop {
            let Some(link) = self.links.get(&id) else {
                return;
            };
            if !link.knows(kind::WALK) {
                return;
            }
            let is_full = link.room(kind::WALK, most) == 0;
            let Some(root) = self.opened(id).and_then(|open| open.next_course(now)) else {
                return;
            };
            let Some(may) = self.or_stop(self.may_ask(&root, peer)) else {
                return;
            };
            if !may {
                // NOTE(ts): kept as due, for when the peer may be asked.
                if let Some(course) = self.course(id, &root) {
                    course.barred = true;
                }
                continue;
            }
            if is_full {
                // NOTE(ts): a run keeps its place until it is over, so one that
                // got something makes way.
                let ending = self.opened(id).map(|open| open.end_runs(now));
                for ask in ending.unwrap_or_default() {
                    self.hand(id, &Frame::Enough(ask));
                }
                return;
            }
            let (wants, limits) = (self.wants, self.options.walk());
            let Some(open) = self.opened(id) else {
                return;
            };
            open.last = Some(root);
            let course = open.courses.entry(root).or_default();
            if let Some(running) = &mut course.running
                && running.wants == wants
            {
                // What is wanted is the same, so the walk goes on.
                running.again = false;
            } else {
                let Some(walk) = self.or_stop(self.node.walk_within(root, *peer, limits)) else {
                    return;
                };
                if let Some(course) = self.course(id, &root) {
                    course.due = false;
                    course.started = now;
                    course.running = Some(Running {
                        walk,
                        wants,
                        got: false,
                        again: false,
                    });
                }
            }
            self.go_on(id, peer, root);
        }
    }

    fn course(&mut self, id: LinkId, root: &Root) -> Option<&mut Course> {
        self.opened(id)?.courses.get_mut(root)
    }

    /// Asks the next thing of a walk, or ends it.
    fn go_on(&mut self, id: LinkId, peer: &PublicKey, root: Root) {
        let Some(mut running) = self
            .course(id, &root)
            .and_then(|course| course.running.take())
        else {
            return;
        };
        if self.or_stop(self.may_ask(&root, peer)) != Some(true) {
            return;
        }
        let space = self.options.reply_bytes;
        let Some(asked) = self.or_stop(self.node.ask(&mut running.walk, space)) else {
            return;
        };
        let Some(ask) = asked else {
            return self.is_over(id, peer, root, &running);
        };
        let theirs = self.links.get(&id).map_or(0, Link::whole_bytes);
        let size = ask.len().saturating_add(kind::RUN.len());
        if size.saturating_add(OVERHEAD) > theirs {
            return self.stuck(id, peer, root, ask.len(), theirs);
        }
        let is_run = self
            .links
            .get(&id)
            .is_some_and(|link| link.knows(kind::RUN));
        let name = if is_run { kind::RUN } else { kind::WALK };
        if self
            .put_ask_as(id, (kind::WALK, name), ask, Awaited::Walk(root))
            .is_some()
            && let Some(course) = self.course(id, &root)
        {
            course.running = Some(running);
        }
    }

    /// Notes how a walk ended.
    fn is_over(&mut self, id: LinkId, peer: &PublicKey, root: Root, running: &Running) {
        let (now, patience) = (self.now, self.options.patience());
        let idle = self.options.walk_idle;
        let Some(course) = self.course(id, &root) else {
            return;
        };
        // NOTE(ts): that something was noted does not say that the walks get
        // further. A peer can say something in one and take it back in the next.
        let is_further = match running.walk.end() {
            Some(End::Slow { left, is_noted, .. }) => {
                is_noted && course.slow.is_none_or(|before| left < before.left)
            }
            _ => false,
        };
        if running.got || is_further {
            course.empty = 0;
            course.stuck = None;
        } else {
            course.brought_nothing(now, patience);
        }
        match running.walk.end() {
            Some(End::Fault(fault)) => {
                course.at_fault = true;
                self.faults.entry(*peer).or_default().insert(root, fault);
                self.events.push(Event::AtFault {
                    peer: *peer,
                    root,
                    fault,
                });
            }
            Some(End::RoomTooSmall { needs }) => {
                let needs = u64::try_from(needs).unwrap_or(u64::MAX);
                self.is_short(id, peer, root, Setting::WalkUnproved, needs);
            }
            Some(End::ReadingTooSmall { needs }) => {
                let needs = u64::try_from(needs).unwrap_or(u64::MAX);
                self.is_short(id, peer, root, Setting::WalkReading, needs);
            }
            Some(End::Slow {
                passed,
                left,
                is_noted,
            }) => {
                course.short = None;
                course.due |= is_further;
                let slow = Slow { left, is_noted };
                if course.slow.replace(slow) != Some(slow) {
                    self.events.push(Event::Slow {
                        peer: *peer,
                        root,
                        passed,
                        left,
                        is_noted,
                        needs: idle.saturating_add(left),
                    });
                }
            }
            Some(End::Through) => {
                course.short = None;
                course.slow = None;
                // NOTE(ts): an earlier walk began the last pass, so this end
                // speaks of what the peer held then.
                course.due |= running.walk.is_resumed();
                if let Some(faults) = self.faults.get_mut(peer) {
                    faults.remove(&root);
                    if faults.is_empty() {
                        self.faults.remove(peer);
                    }
                }
            }
            // NOTE(ts): a later walk may do better. One that brought nothing
            // waits for news or the refresh, or it would begin again and again.
            // One that an earlier walk began can lack only what it was given
            // before the cut. The next one begins at the start, so this follows
            // once.
            Some(End::BrokenOff) => course.due |= running.got || running.walk.is_resumed(),
            Some(End::Refused) | None => {}
        }
    }

    /// Notes that a walk ended since `setting` was too small, and tells the
    /// program when that is new. A fault that the peer showed before stands.
    fn is_short(&mut self, id: LinkId, peer: &PublicKey, root: Root, setting: Setting, needs: u64) {
        let Some(kept) = self.or_stop(self.node.unbelieved_bytes(&root, peer)) else {
            return;
        };
        let Some(course) = self.course(id, &root) else {
            return;
        };
        let short = Short {
            setting,
            needs,
            kept,
        };
        let before = course.short.replace(short);
        if before.is_none_or(|before| (before.setting, before.needs) != (setting, needs)) {
            self.events.push(Event::TooSmall {
                peer: *peer,
                root,
                setting,
                needs,
            });
        }
    }

    /// Has a root walked again for which there was no room and is some by now:
    /// what this node kept of the peer without believing it counts now.
    fn look_for_room(&mut self, id: LinkId, root: Root, peer: &PublicKey, short: Option<Short>) {
        let Some(short) = short.filter(|short| short.setting == Setting::WalkUnproved) else {
            return;
        };
        let Some(kept) = self.or_stop(self.node.unbelieved_bytes(&root, peer)) else {
            return;
        };
        if kept < short.kept
            && let Some(course) = self.course(id, &root)
        {
            course.has_room();
            course.short = Some(Short { kept, ..short });
        }
    }

    /// Ends a walk that cannot go on. The program hears of it once, until
    /// a walk brings something or another size is in the way.
    fn stuck(&mut self, id: LinkId, peer: &PublicKey, root: Root, bytes: usize, limit: usize) {
        let size = |size: usize| u64::try_from(size).unwrap_or(u64::MAX);
        let (bytes, limit) = (size(bytes), size(limit));
        let (now, patience) = (self.now, self.options.patience());
        let Some(course) = self.course(id, &root) else {
            return;
        };
        course.was_refused(now, 0, patience);
        if course.stuck.replace((bytes, limit)) == Some((bytes, limit)) {
            return;
        }
        self.events.push(Event::Stuck {
            peer: *peer,
            root,
            bytes,
            limit,
        });
    }

    /// Has a walk ask on when its turn comes.
    pub(super) fn ask_again(&mut self, id: LinkId, root: &Root) {
        if let Some(running) = self.course(id, root).and_then(|one| one.running.as_mut()) {
            running.again = true;
        }
    }

    /// Whether a source that answers the ask with the hash `next` by itself
    /// gives what this walk asks next. If so it was asked by this.
    fn is_asked(&mut self, walk: &mut Walk, peer: &PublicKey, root: Root, next: [u8; 32]) -> bool {
        // NOTE(ts): a run is judged at each reply, as an ask would be.
        if self.or_stop(self.may_ask(&root, peer)) != Some(true) {
            return false;
        }
        self.or_stop(self.node.ask_on(walk)).flatten() == Some(next)
    }

    /// Takes the answer to an ask of a walk. `next` is the hash of what a
    /// source answers next by itself. Answers whether this node takes that.
    pub(super) fn take_walk(
        &mut self,
        id: LinkId,
        peer: &PublicKey,
        root: Root,
        outcome: Outcome,
        next: Option<[u8; 32]>,
    ) -> bool {
        let (now, wants) = (self.now, self.wants);
        let patience = self.options.patience();
        let Some(course) = self.course(id, &root) else {
            return false;
        };
        let Some(mut running) = course.running.take() else {
            return false;
        };
        // NOTE(ts): what is wanted changed since the ask, and the reply
        // speaks of what was wanted then.
        if running.wants != wants {
            course.due = true;
            return false;
        }
        let body = match outcome {
            Outcome::Body(body) | Outcome::Run { reply: body, .. } => {
                course.refused = 0;
                body
            }
            // NOTE(ts): it said that it knows walks, so this is a fault of
            // its own.
            Outcome::UnknownKind | Outcome::Over => {
                course.was_refused(now, 0, patience);
                return false;
            }
            Outcome::Later(wait) => {
                course.was_refused(now, wait, patience);
                running.again = true;
                course.running = Some(running);
                return false;
            }
            Outcome::TooLong(bytes) => {
                let limit = self.longest_whole(id);
                let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
                self.stuck(id, peer, root, bytes, limit);
                return false;
            }
        };
        let stored = self.journal.take_stored();
        let taken = self.node.take_reply(&mut running.walk, &body);
        let Some(taken) = self.or_stop(taken) else {
            return false;
        };
        let brought = self.journal.take_stored();
        // NOTE(ts): only entries count. A peer that is believed can have
        // something noted with each reply, and take it back with the next.
        running.got |= !brought.records.is_empty();
        self.heed(stored);
        self.heed(brought);
        if !taken.is_empty() {
            self.events.push(Event::Took {
                peer: *peer,
                root,
                taken,
            });
        }
        // NOTE(ts): it asks on when its turn comes, so that a long walk does
        // not keep its place in the window until it is over.
        let goes_on = next.is_some_and(|next| self.is_asked(&mut running.walk, peer, root, next));
        running.again = !goes_on;
        if let Some(course) = self.course(id, &root) {
            course.running = Some(running);
        }
        goes_on
    }
}
