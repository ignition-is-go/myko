//! When a node walks a peer, and what it tells a peer of itself.

use std::collections::BTreeSet;

use myko_entry::{
    Ask, Content, Delivery, Holder, NodeId, Opened, Part, PublicKey, Root, Signer, Statement,
};
use myko_journal::{Journal, JournalError, Record};
use myko_node::End;

use super::{
    Closing, Event, Hub, LinkId, kind,
    link::{Awaited, Course, Link, Open, Running, Stage},
};
use crate::frame::{Front, News, OVERHEAD, Outcome};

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
    fn opened(&mut self, id: LinkId) -> Option<&mut Open> {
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
        for root in self.node.roots() {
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
        let mut roots = Vec::new();
        for root in self.node.roots() {
            match self.or_stop(self.is_wanted(&root)) {
                Some(true) => roots.push(root),
                Some(false) => {}
                None => return,
            }
        }
        if let Some(open) = self.opened(link) {
            for root in roots {
                open.courses.entry(root).or_default().due = true;
            }
        }
    }

    pub(super) fn walk_everything(&mut self) {
        let peers: Vec<_> = self.open.keys().copied().collect();
        for peer in peers {
            self.walk_all_of(&peer);
        }
    }

    /// Marks the roots that were not walked for as long as the options say.
    pub(super) fn refresh(&mut self, now: u64) {
        let every = self.options.refresh_ms;
        for link in self.links.values_mut() {
            if let Stage::Open(open) = &mut link.stage {
                for course in open.courses.values_mut() {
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
    fn is_for(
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
        if is_all || is_news || is_other {
            *open.news.entry(root).or_default() |= is_news || is_other;
        }
        open.reads.insert(root, parts);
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
        let roots = self.node.roots();
        let pairs = |after: Option<(PublicKey, Root)>| {
            let peers = self.open.iter();
            peers
                .flat_map(|(peer, link)| roots.iter().map(move |root| (*peer, *root, *link)))
                .filter(move |(peer, root, _)| Some((*peer, *root)) > after)
        };
        let all = self.open.len().saturating_mul(roots.len());
        let most = match self.options.rights {
            0 => all,
            some => some.min(all),
        };
        let looked: Vec<_> = pairs(self.looked).chain(pairs(None)).take(most).collect();
        self.looked = looked.last().map(|(peer, root, _)| (*peer, *root));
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

    /// Notes what a peer was told by the answer to an ask of a walk.
    pub(super) fn answered_walk(&mut self, id: LinkId, body: &[u8]) {
        let is_partial = self
            .opened(id)
            .is_some_and(|open| open.reads.values().any(|parts| !parts.contains(&Part::All)));
        if !is_partial {
            return;
        }
        let Ok(root) = Ask::decode(body).map(|ask| *ask.root()) else {
            return;
        };
        self.note_sure(id, root);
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
            hash: self.node.newest(&root)?,
            // NOTE(ts): a node that wants a part may hold every newest entry
            // and still not know what is in the part.
            whole: self.node.wants(&root)?.all(|part| *part == Part::All)
                && self.node.gaps(&root, &Part::All)?.is_empty(),
        };
        self.fronts.insert(root, front);
        Ok(front)
    }

    /// Sends what there is room for, on every connection.
    pub(super) fn pump(&mut self) {
        for root in std::mem::take(&mut self.noted) {
            self.changed(root, &[]);
        }
        let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
        for (peer, link) in open {
            self.tell_news(link);
            self.start_walks(link, &peer);
        }
    }

    fn tell_news(&mut self, id: LinkId) {
        let most = self.options.asks;
        let Some(link) = self.links.get(&id) else {
            return;
        };
        if link.room(most) == 0 || !link.knows(kind::NEWS) {
            return;
        }
        let space = link.frame_bytes().saturating_sub(OVERHEAD);
        let fit = space.checked_div(NEWS_BYTES).unwrap_or(0).max(1);
        let Stage::Open(open) = &link.stage else {
            return;
        };
        if open.news.is_empty() || open.has_news_out() || self.now < open.quiet {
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
        let now = self.now;
        if let Outcome::Later(wait) = outcome
            && let Some(open) = self.opened(id)
        {
            open.quiet = now.saturating_add(*wait);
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
        let now = self.now;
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
            let (after, most) = (self.options.lull_after, self.options.lull_ms);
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
            open.courses.entry(root).or_default().look(now, after, most);
        }
    }

    fn start_walks(&mut self, id: LinkId, peer: &PublicKey) {
        let (most, now) = (self.options.asks, self.now);
        loop {
            let Some(link) = self.links.get(&id) else {
                return;
            };
            let Stage::Open(open) = &link.stage else {
                return;
            };
            // NOTE(ts): one place stays free for news, when there is more
            // than one.
            let left = link.room(most);
            let is_last = left == 1 && !open.pending.is_empty() && !open.has_news_out();
            if left == 0 || is_last || !link.knows(kind::WALK) {
                return;
            }
            let due = open.courses.iter().filter(|(_, course)| course.due);
            let may: Result<Vec<_>, _> = due
                .map(|(root, _)| Ok((*root, self.may_ask(root, peer)?)))
                .collect();
            let Some(may) = self.or_stop(may) else {
                return;
            };
            let may = may.into_iter().filter(|(_, may)| *may);
            let may = may.map(|(root, _)| root).collect();
            let next = self.opened(id).and_then(|open| open.next_course(now, &may));
            let Some(root) = next else {
                return;
            };
            let Some(walk) = self.or_stop(self.node.walk(root, *peer)) else {
                return;
            };
            let running = Running {
                walk,
                wants: self.wants,
                got: false,
            };
            if let Some(open) = self.opened(id) {
                open.last = Some(root);
                let course = open.courses.entry(root).or_default();
                course.due = false;
                course.started = now;
                course.running = Some(running);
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
        let (now, after, most) = (self.now, self.options.lull_after, self.options.lull_ms);
        let space = self.options.reply_bytes;
        let Some(asked) = self.or_stop(self.node.ask(&mut running.walk, space)) else {
            return;
        };
        let Some(ask) = asked else {
            if let Some(course) = self.course(id, &root) {
                if running.got {
                    course.empty = 0;
                    course.stuck = None;
                } else {
                    course.empty = course.empty.saturating_add(1);
                }
                // NOTE(ts): the peer has more, and gave too little of it.
                if running.walk.end() == Some(End::BrokenOff) {
                    course.look(now, after, most);
                }
            }
            return;
        };
        let theirs = self.links.get(&id).map_or(0, Link::frame_bytes);
        if !super::link::fits(ask.len(), theirs) {
            return self.stuck(id, peer, root, ask.len(), theirs);
        }
        if self
            .put_ask(id, kind::WALK, ask, Awaited::Walk(root))
            .is_some()
            && let Some(course) = self.course(id, &root)
        {
            course.running = Some(running);
        }
    }

    /// Ends a walk that cannot go on. The program hears of it once, until
    /// a walk brings something or another size is in the way.
    fn stuck(&mut self, id: LinkId, peer: &PublicKey, root: Root, bytes: usize, limit: usize) {
        let size = |size: usize| u64::try_from(size).unwrap_or(u64::MAX);
        let (bytes, limit) = (size(bytes), size(limit));
        let Some(course) = self.course(id, &root) else {
            return;
        };
        course.empty = course.empty.saturating_add(1);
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

    /// Takes the answer to an ask of a walk.
    pub(super) fn take_walk(&mut self, id: LinkId, peer: &PublicKey, root: Root, outcome: Outcome) {
        let (now, wants) = (self.now, self.wants);
        let Some(course) = self.course(id, &root) else {
            return;
        };
        let Some(mut running) = course.running.take() else {
            return;
        };
        // NOTE(ts): what is wanted changed since the ask, and the reply
        // speaks of what was wanted then.
        if running.wants != wants {
            course.due = true;
            return;
        }
        let body = match outcome {
            Outcome::Body(body) => body,
            // NOTE(ts): it said that it knows walks, so this is a fault of
            // its own, and it counts as a walk that brought nothing.
            Outcome::UnknownKind => {
                course.empty = course.empty.saturating_add(1);
                return;
            }
            Outcome::Later(wait) => {
                course.after = now.saturating_add(wait);
                course.due = true;
                return;
            }
            Outcome::TooLong(bytes) => {
                let limit = self.longest(id);
                let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
                return self.stuck(id, peer, root, bytes, limit);
            }
        };
        let stored = self.journal.take_stored();
        let taken = self.node.take_reply(&mut running.walk, &body);
        let Some(taken) = self.or_stop(taken) else {
            return;
        };
        let brought = self.journal.take_stored();
        running.got |= brought.notes || !brought.records.is_empty();
        if brought.notes {
            self.noted.insert(root);
        }
        self.heed(stored.records);
        self.heed(brought.records);
        if !taken.is_empty() {
            self.events.push(Event::Took {
                peer: *peer,
                root,
                taken,
            });
        }
        if let Some(course) = self.course(id, &root) {
            course.running = Some(running);
        }
        self.go_on(id, peer, root);
    }
}
