//! When a node walks a peer, and what it tells a peer of itself.

use std::collections::BTreeSet;

use myko_entry::{Part, PublicKey, Root, Signer};
use myko_journal::Journal;

use super::{
    Closing, Event, Hub, LinkId, kind,
    link::{Awaited, Course, Link, Open, Reads, Running, Stage},
};
use crate::frame::{Front, News, OVERHEAD, Outcome};

/// The bytes one piece of news takes at the most.
const NEWS_BYTES: usize = 160;
/// The first wait after walks that brought nothing, in milliseconds.
const FIRST_LULL: u64 = 10;

impl<J: Journal, S: Signer> Hub<J, S> {
    fn opened(&mut self, id: LinkId) -> Option<&mut Open> {
        match &mut self.links.get_mut(&id)?.stage {
            Stage::Open(open) => Some(open),
            Stage::Listening | Stage::Dialed(_) => None,
        }
    }

    pub(super) fn reads(&self, root: &Root, peer: &PublicKey) -> Option<Reads> {
        match self.node.readable(root, peer).as_slice() {
            [] => None,
            parts if parts.contains(&Part::All) => Some(Reads::All),
            _ => Some(Reads::Some),
        }
    }

    fn is_wanted(&self, root: &Root) -> bool {
        self.node.wants(root).next().is_some()
    }

    /// Marks every root as one to walk from this peer.
    pub(super) fn walk_all_of(&mut self, peer: &PublicKey) {
        let Some(link) = self.open.get(peer).copied() else {
            return;
        };
        let roots: Vec<_> = self
            .node
            .roots()
            .into_iter()
            .filter(|root| self.is_wanted(root))
            .collect();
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
    pub(super) fn changed(&mut self, root: Root, by_entry: bool) {
        self.fronts.remove(&(root, true));
        self.fronts.remove(&(root, false));
        if by_entry && !self.events.contains(&Event::Changed(root)) {
            self.events.push(Event::Changed(root));
        }
        let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
        for (peer, link) in open {
            let reads = self.reads(&root, &peer);
            let Some(open) = self.opened(link) else {
                continue;
            };
            let had = if let Some(reads) = reads {
                *open.news.entry(root).or_default() |= by_entry;
                open.reads.insert(root, reads)
            } else {
                open.news.remove(&root);
                open.told.remove(&root);
                open.reads.remove(&root)
            };
            if had.is_some() != reads.is_some() {
                self.state_terms(link);
                // NOTE(ts): it may be asked now, and what it holds is news.
                if had.is_none()
                    && self.is_wanted(&root)
                    && let Some(open) = self.opened(link)
                {
                    open.courses.entry(root).or_default().due = true;
                }
            }
        }
    }

    /// How far this node is with a root, in the words of its next ask. Two
    /// nodes that would ask the same hold the same newest entries.
    fn front(&mut self, root: Root, peer: &PublicKey) -> Option<Front> {
        let owner = self.node.owner_of(&root).ok().flatten();
        let nodes = owner.and_then(|owner| self.node.designated(&owner).ok().flatten());
        let is_owners = nodes.is_some_and(|nodes| {
            let mut members = nodes.members().iter();
            members.any(|member| member.key == *peer)
        });
        if let Some(front) = self.fronts.get(&(root, is_owners)) {
            return *front;
        }
        let mut walk = self.node.walk(root, *peer);
        let front = self
            .node
            .ask(&mut walk, self.options.reply_bytes)
            .map(|ask| {
                let hash = *blake3::hash(&ask).as_bytes();
                let whole = self
                    .node
                    .wants(&root)
                    .all(|part| self.node.gaps(&root, part).is_empty());
                Front { hash, whole }
            });
        self.fronts.insert((root, is_owners), front);
        front
    }

    /// Sends what there is room for, on every connection.
    pub(super) fn pump(&mut self) {
        for root in std::mem::take(&mut self.noted) {
            self.changed(root, false);
        }
        let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
        for (peer, link) in open {
            self.tell_news(link, &peer);
            self.start_walks(link, &peer);
        }
    }

    fn tell_news(&mut self, id: LinkId, peer: &PublicKey) {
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
        if open.news.is_empty() || open.has_news_out() {
            return;
        }
        let roots: Vec<_> = open
            .news
            .iter()
            .take(fit)
            .map(|(root, by_entry)| (*root, *by_entry, open.reads.get(root).copied()))
            .collect();
        let mut news = Vec::new();
        for (root, by_entry, reads) in roots {
            let front = self.front(root, peer);
            let Some(open) = self.opened(id) else {
                return;
            };
            open.news.remove(&root);
            // NOTE(ts): a peer that lacks nothing and holds the same newest
            // entries has nothing to ask. One that was told the same before
            // has not either, unless an entry it holds as a header came in
            // whole here.
            let has_it = front.is_some_and(|front| {
                let heard = open.heard.get(&root);
                heard.is_some_and(|heard| heard.whole && heard.hash == front.hash)
                    || !by_entry && open.told.get(&root) == Some(&front)
            });
            match front {
                Some(front) => open.told.insert(root, front),
                None => open.told.remove(&root),
            };
            if !has_it {
                news.push(News {
                    root,
                    front: front.filter(|_| reads == Some(Reads::All)),
                });
            }
        }
        if !news.is_empty() {
            self.put_ask(id, kind::NEWS, News::encode_all(&news), Awaited::News);
        }
    }

    /// Takes news from a peer. It says where to look and is believed in
    /// nothing else.
    pub(super) fn hear(&mut self, id: LinkId, body: &[u8]) {
        let Ok(news) = News::decode_all(body) else {
            return self.close(id, Closing::Garbage);
        };
        let Some(peer) = self.opened(id).map(|open| open.key) else {
            return;
        };
        let now = self.now;
        for News { root, front } in news {
            // NOTE(ts): only of roots this node copies, so what a peer says
            // takes no memory here that this node did not ask for.
            if !self.is_wanted(&root) {
                continue;
            }
            let mine = self.front(root, &peer);
            let (after, most) = (self.options.lull_after, self.options.lull_ms);
            let Some(open) = self.opened(id) else {
                return;
            };
            match front {
                Some(front) => open.heard.insert(root, front),
                None => open.heard.remove(&root),
            };
            if let (Some(mine), Some(front)) = (mine, front)
                && mine.whole
                && mine.hash == front.hash
            {
                continue;
            }
            let course = open.courses.entry(root).or_default();
            if let Some(beyond) = course.empty.checked_sub(after)
                && !course.due
            {
                let wait = 1_u64
                    .checked_shl(beyond)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(FIRST_LULL);
                course.after = now.saturating_add(wait.min(most));
            }
            course.due = true;
        }
    }

    /// Whether this node may ask the peer about a root. An ask says which
    /// entries this node holds.
    fn may_ask(&self, root: &Root, peer: &PublicKey, open: &Open) -> bool {
        open.reads.contains_key(root)
            || self.named.get(peer).is_some_and(|about| about.covers(root))
    }

    fn start_walks(&mut self, id: LinkId, peer: &PublicKey) {
        let most = self.options.asks;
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
            let may: BTreeSet<_> = open
                .courses
                .iter()
                .filter(|(root, course)| course.due && self.may_ask(root, peer, open))
                .map(|(root, _)| *root)
                .collect();
            let Some(root) = open.next_course(self.now, &may) else {
                return;
            };
            let running = Running {
                walk: self.node.walk(root, *peer),
                wants: self.wants,
                got: false,
            };
            let now = self.now;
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
        let space = self.options.reply_bytes;
        let Some(ask) = self.node.ask(&mut running.walk, space) else {
            if let Some(course) = self.course(id, &root) {
                course.empty = if running.got {
                    0
                } else {
                    course.empty.saturating_add(1)
                };
            }
            return;
        };
        let theirs = self.links.get(&id).map_or(0, Link::frame_bytes);
        if !super::link::fits(ask.len(), theirs) {
            return self.stuck(peer, root, ask.len(), theirs);
        }
        if self
            .put_ask(id, kind::WALK, ask, Awaited::Walk(root))
            .is_some()
            && let Some(course) = self.course(id, &root)
        {
            course.running = Some(running);
        }
    }

    fn stuck(&mut self, peer: &PublicKey, root: Root, bytes: usize, limit: usize) {
        let size = |size: usize| u64::try_from(size).unwrap_or(u64::MAX);
        self.events.push(Event::Stuck {
            peer: *peer,
            root,
            bytes: size(bytes),
            limit: size(limit),
        });
    }

    /// Takes the answer to an ask of a walk.
    pub(super) fn take_walk(&mut self, id: LinkId, peer: &PublicKey, root: Root, outcome: Outcome) {
        let wants = self.wants;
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
            Outcome::UnknownKind => return,
            Outcome::TooLong(bytes) => {
                let limit = self.longest(id);
                let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
                return self.stuck(peer, root, bytes, limit);
            }
        };
        let stored = self.journal.take_stored();
        // NOTE(ts): a failure of the journal shows at the flush.
        let Ok(taken) = self.node.take_reply(&mut running.walk, &body) else {
            return;
        };
        let brought = self.journal.take_stored();
        running.got |= brought.notes || !brought.chains.is_empty();
        if brought.notes {
            self.noted.insert(root);
        }
        self.heed(&stored.chains);
        self.heed(&brought.chains);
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
