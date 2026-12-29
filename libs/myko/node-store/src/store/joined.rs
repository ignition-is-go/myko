//! The store's thread as a node among others.
//!
//! One round: the peers are heard, what they said they let this node read is
//! followed, changes of access are stated, all of it is counted and stored in
//! the commit of the round, and only then is anything sent. After that the
//! rows that peers changed are handed to whoever shows them.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    item::{SharedAt, TypeKind, item_origin, type_kind},
    server::{NetworkHealth, PeerHealth, RootHealth},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Access, CONTROL, ChainId, Content, Delivery, EntryId, Grant, Holder, NodeId, Opened, PublicKey,
    Removal, Removed, Root, Scope, Sequence, Signer as _, Statement, Subject, ThingId, TypeName,
};
use myko_journal::{Journal, JournalError};
use myko_node::HeadReading;
use myko_peer::{Event, Outcome};

use super::{Gate, Looked, NodeKey, StoreHub, StoreNode, Worker, locked};
use crate::{
    counts::RowKey,
    grouped::Shared,
    net::{AccessChange, Asked, Asks, Driver, JoinFor, Net, Start, To},
    offers::{Parted, decode_heads, last_of},
    places::Under,
};

type Reply = flume::Sender<Result<(), String>>;
type StoreDriver<J> = Box<dyn Driver<Shared<J>, NodeKey>>;
/// The hub that a network did not take, when it gave it back, and why.
type NotJoined<J> = (Option<Box<StoreHub<J>>>, String);

/// What a network is given of the store when it takes the hub over.
pub(super) fn start(key: &NodeKey, gate: &Arc<Gate>) -> Start {
    let gate = Arc::clone(gate);
    Start {
        secret: key.0.seed(),
        key: key.public(),
        wake: Box::new(move || gate.net_woke()),
    }
}

/// Hands the hub to the network that was asked for.
pub(super) fn join<J: Journal + Send + 'static>(
    network: Asked,
    hub: StoreHub<J>,
    start: Start,
) -> Result<StoreDriver<J>, NotJoined<J>> {
    match network.downcast::<Box<dyn JoinFor<Shared<J>, NodeKey>>>() {
        Ok(network) => network.join_for(hub, start),
        Err(_) => Err((
            Some(Box::new(hub)),
            "the network was made for another journal than this store has".to_owned(),
        )),
    }
}

/// A change of access that takes something away from a peer, and waits until
/// the peer has heard of it and this node has what the peer wrote until then.
pub(super) struct Parting {
    change: AccessChange,
    reply: Reply,
    peer: PublicKey,
    root: Root,
    /// The ask that the peer has not answered yet. There is none while the
    /// peer is not connected or takes no ask: it is asked when it does.
    ask: Option<u64>,
    /// The grants that the peer is told to write by no more.
    grants: Parted,
    /// Since when the peer is not connected. `None` while it is: a peer that
    /// is connected is waited for until it has answered.
    away: Option<Instant>,
    /// The last entry that the peer wrote under the root, once it answered.
    wrote: Option<u64>,
    /// Whether the peer answered nothing that reads.
    is_deaf: bool,
}

/// What a change of access does to the statements under a root.
struct Planned {
    root: Root,
    holder: Holder,
    scope: Scope,
    /// The grants of the holder for the scope that the change takes away.
    removes: Vec<(EntryId, Access)>,
    /// Whether the grant that the change gives stands already.
    stands: bool,
}

fn failed(error: impl std::fmt::Display) -> JournalError {
    JournalError(error.to_string())
}

impl<J: Journal + Send + 'static> Worker<J> {
    /// Takes what other threads asked. A network to join is given back, since
    /// only the thread's own loop can hand the hub over.
    pub(super) fn asked(&mut self, asks: Asks) -> Option<(Asked, Reply)> {
        self.again.extend(asks.again);
        self.access.extend(asks.access);
        asks.join
    }

    pub(super) fn after_join(&mut self, answer: &Result<(), String>) {
        if answer.is_ok() {
            self.offers.listen(self.net.hub_mut());
            self.round_due = true;
        }
        if let Err(error) = self.say_health() {
            tracing::warn!(%error, "the state of the network could not be read");
        }
    }

    /// How long the thread may sleep before the peers are heard again. `None`
    /// for a store that is alone.
    pub(super) fn rest(&mut self) -> Option<Duration> {
        let Net::Joined(driver) = &mut self.net else {
            return None;
        };
        if std::mem::take(&mut self.soon) {
            return Some(Duration::ZERO);
        }
        // A change of access that waits for a peer that is away is stated
        // when its time is over, also when nothing else wakes the thread.
        let over = crate::net::part_wait().and_then(|limit| {
            let away = self.parting.iter().filter_map(|parting| parting.away);
            away.map(|away| limit.saturating_sub(away.elapsed())).min()
        });
        let rest = driver.rest();
        Some(over.map_or(rest, |over| rest.min(over)))
    }

    /// The first half of a round, before the commit.
    pub(super) fn hear(&mut self) -> Result<(), JournalError> {
        if let Net::Joined(driver) = &mut self.net {
            driver.hear();
        }
        if let Some(error) = self.net.hub().stopped() {
            return Err(error.clone());
        }
        let followed = self.offers.follow(self.net.hub_mut())?;
        self.health_due |= followed.is_told || !followed.dropped.is_empty();
        if followed.is_told || !followed.dropped.is_empty() {
            self.note_gone()?;
        }
        if followed.is_told || !followed.is_empty() {
            self.soon = true;
            self.reshown.extend(followed.changed);
            self.reshown.extend(followed.dropped);
            self.counting.told.clone_from(self.offers.writes());
            self.counting.regrant(self.net.node())?;
        }
        self.change_access();
        self.take_in()
    }

    /// The second half of a round, after the commit: peers hear what they may
    /// read, and what rests on the commit leaves.
    pub(super) fn send(&mut self) -> Result<(), JournalError> {
        let stated = std::mem::take(&mut self.counting.stated);
        if stated {
            self.offers.due();
        }
        if self.net.is_joined() {
            self.offers.tell(self.net.hub_mut())?;
        }
        let now = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let events = self.net.send(now);
        if !self.net.is_joined() {
            return Ok(());
        }
        let mut is_changed = stated || std::mem::take(&mut self.health_due);
        for event in events {
            match event {
                Event::Opened { peer, .. } => {
                    tracing::info!(%peer, "a peer is connected");
                    self.offers.due();
                    self.soon = true;
                    is_changed = true;
                }
                Event::Closed {
                    peer: Some(peer),
                    why,
                    ..
                } => {
                    tracing::info!(%peer, ?why, "a peer is gone");
                    self.offers.closed(&peer);
                    self.heard_parting(&peer, None);
                    is_changed = true;
                }
                Event::Answered { peer, ask, outcome } => {
                    self.heard_parting(&peer, Some((ask, outcome.as_ref())));
                }
                Event::Changed(_) => is_changed = true,
                _ => {}
            }
        }
        if is_changed {
            self.say_health()?;
        }
        Ok(())
    }

    /// States the changes of access that were asked. Whoever asked is answered
    /// when the commit of this round is stored.
    fn change_access(&mut self) {
        for (change, reply) in std::mem::take(&mut self.access) {
            self.give_way(&change);
            match self.part(&change) {
                Ok(Some((peer, root, grants))) => {
                    self.parting.push(Parting {
                        change,
                        reply,
                        peer,
                        root,
                        ask: None,
                        grants,
                        away: None,
                        wrote: None,
                        is_deaf: false,
                    });
                    continue;
                }
                Ok(None) => {}
                Err(why) => {
                    drop(reply.send(Err(why)));
                    continue;
                }
            }
            match self.change_one(&change) {
                Ok(()) => self.access_asked.push(reply),
                Err(why) => drop(reply.send(Err(why))),
            }
        }
        // A peer whose connection is being made, or was just replaced, takes
        // the ask a moment later.
        for at in 0..self.parting.len() {
            let Some(parting) = self.parting.get(at) else {
                break;
            };
            if parting.ask.is_some() || parting.wrote.is_some() || parting.is_deaf {
                continue;
            }
            let peer = parting.peer;
            let asked = self.offers.ask(self.net.hub_mut(), &peer);
            // A journal that fails says so in the round.
            if let (Ok(ask), Some(parting)) = (asked, self.parting.get_mut(at)) {
                parting.ask = ask;
            }
        }
        // The time of a peer counts only while it is away. One that is
        // connected and slow is waited for, so it loses nothing.
        let connected: BTreeSet<PublicKey> = self.net.hub().connected().collect();
        let now = Instant::now();
        for parting in &mut self.parting {
            if connected.contains(&parting.peer) {
                parting.away = None;
            } else {
                parting.away.get_or_insert(now);
            }
        }
        let limit = crate::net::part_wait();
        let node = self.net.node();
        let is_over = |parting: &Parting| {
            let chain = ChainId::of(&parting.peer, &parting.root);
            // A journal that fails says so in the round, and nothing is
            // stated then.
            let has = |wrote: u64| last_of(node, &chain).is_ok_and(|has| has >= wrote);
            let away = parting.away.map(|away| away.elapsed());
            parting.is_deaf
                || parting.wrote.is_some_and(has)
                || limit.is_some_and(|limit| away.is_some_and(|away| away >= limit))
        };
        let (over, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.parting)
            .into_iter()
            .partition(is_over);
        // A peer that is away is asked when it connects, which wakes the
        // thread. The others answer in a moment.
        let is_due = |parting: &Parting| parting.ask.is_some() || parting.wrote.is_some();
        self.soon |= waiting.iter().any(is_due);
        self.parting = waiting;
        for parting in over {
            let chain = ChainId::of(&parting.peer, &parting.root);
            let has = last_of(self.net.node(), &chain).unwrap_or(0);
            if parting.wrote.is_none_or(|wrote| has < wrote) {
                tracing::warn!(
                    peer = %parting.peer,
                    root = %parting.root,
                    answered = ?parting.wrote,
                    has,
                    "a peer was away for longer than this node waits for it to hear of a change \
                     of its access, or it gave no answer that reads. The change is stated now, \
                     and what the peer wrote and this node does not have is cut"
                );
            }
            self.offers
                .parted(&parting.peer, &parting.root, &parting.grants);
            match self.change_one(&parting.change) {
                Ok(()) => self.access_asked.push(parting.reply),
                Err(why) => drop(parting.reply.send(Err(why))),
            }
        }
    }

    /// Ends every change that waits for the peer and is for the same holder
    /// and the same part of the same root as `change`, which came later. The
    /// later one counts, so the one that waits is not stated, and whoever
    /// asked for it is told so. Otherwise a grant that is given while a
    /// removal waits would be taken away again by that removal.
    fn give_way(&mut self, change: &AccessChange) {
        let is_same = |parting: &Parting| {
            let waits = &parting.change;
            waits.root == change.root && waits.to == change.to && waits.only == change.only
        };
        let (same, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.parting)
            .into_iter()
            .partition(is_same);
        self.parting = waiting;
        for parting in same {
            // The peer may write by those grants again, unless the later
            // change takes them away itself.
            self.offers
                .parted(&parting.peer, &parting.root, &parting.grants);
            let why = "this change of access was not made: it waited for the holder, and a \
                       later change for the same holder and the same part of the root took \
                       its place. The later one counts";
            drop(parting.reply.send(Err(why.to_owned())));
        }
    }

    /// What `change` does to the statements that stand.
    fn plan(&self, change: &AccessChange) -> Result<Planned, String> {
        let (ty, id) = &change.root;
        match type_kind(ty) {
            TypeKind::Shared(SharedAt::Root) => {}
            TypeKind::Shared(SharedAt::Below) => {
                return Err(format!(
                    "{ty} is no root type: its rows are below a securable row. Access for a \
                     server is given on the topmost securable row, and covers every row below it"
                ));
            }
            TypeKind::Local | TypeKind::Transient => {
                return Err(format!(
                    "{ty} is no root type: it is not securable, so no server is given access \
                     to a row of it"
                ));
            }
        }
        let home = self.counting.counts.read().home(&change.root);
        let root = match home {
            Some(root @ Root::Thing(_)) => root,
            Some(Root::Principal(_)) => {
                return Err(format!(
                    "{ty} {id} stays with this server: a build from before servers shared rows \
                     wrote it, and a row keeps the root of its first write. So no other server \
                     can be given access to it"
                ));
            }
            None => return Err(format!("the store holds no {ty} {id}")),
        };
        let owner = self.net.node().owner_of(&root);
        if owner.map_err(|error| error.to_string())? != Some(self.owner) {
            return Err(format!(
                "{ty} {id} is under a root that another principal owns. Only a server of its \
                 owner gives access to it or takes it away"
            ));
        }
        let holder = match change.to {
            To::Node(key) => Holder::Node(NodeId::of_first_key(&key)),
            To::Principal(_) if change.access.is_some() => {
                return Err(
                    "access for a principal is not built yet, so nothing was given. Give it to \
                     each node of the principal by the key of the node"
                        .to_owned(),
                );
            }
            To::Principal(principal) => Holder::Principal(principal),
        };
        let scope = scope_of(change)?;
        let standing = self.net.node().grants(&root);
        let standing = standing.map_err(|error| error.to_string())?;
        let held = || standing.iter().filter(|(_, grant)| grant.holder == holder);
        let same = |grant: &Grant| same_scope(&grant.scope, &scope);
        // A holder has one grant for a scope, and the later one counts.
        let removes = held()
            .filter(|(_, grant)| same(grant) && Some(grant.access) != change.access)
            .map(|(id, grant)| (*id, grant.access))
            .collect();
        Ok(Planned {
            root,
            stands: held().any(|(_, grant)| same(grant) && Some(grant.access) == change.access),
            holder,
            scope,
            removes,
        })
    }

    /// Notes that a node of the settings is to write no more by the grants
    /// that `change` takes away, when one of them lets it write. The node is
    /// asked until it takes the ask, and the change is stated once it has
    /// answered and this node holds what it wrote until then. So no change
    /// that the node was answered for is cut, also when its connection is
    /// just being made or its disk is slow. A node that is away is waited
    /// for no longer than [`crate::net::part_wait`] says, counted from when
    /// its connection was gone.
    ///
    /// A node whose last grant goes hears of that when it connects again,
    /// which it does at once: the hub ends its connection with the removal.
    fn part(&mut self, change: &AccessChange) -> Result<Option<(PublicKey, Root, Parted)>, String> {
        let To::Node(peer) = &change.to else {
            return Ok(None);
        };
        if !self.net.is_joined() {
            return Ok(None);
        }
        let planned = self.plan(change)?;
        let writes = planned.removes.iter();
        let parted: Parted = writes
            .filter(|(_, access)| access.allows(Access::Write))
            .map(|(id, _)| *id)
            .collect();
        if parted.is_empty() {
            return Ok(None);
        }
        let root = planned.root;
        let is_told = self.offers.part(self.net.hub(), peer, root, &parted);
        Ok(is_told.then_some((*peer, root, parted)))
    }

    /// Notes what a peer answered to the word of a change of its access, or
    /// that it is gone.
    fn heard_parting(&mut self, peer: &PublicKey, answer: Option<(u64, Option<&Outcome>)>) {
        for parting in &mut self.parting {
            if parting.peer != *peer {
                continue;
            }
            let Some((ask, outcome)) = answer else {
                // The connection is gone, and the ask with it. The peer is
                // asked again when it is back.
                parting.ask = None;
                self.soon = true;
                continue;
            };
            if parting.ask != Some(ask) {
                continue;
            }
            parting.ask = None;
            self.soon = true;
            let body = match outcome {
                Some(Outcome::Body(body)) => Some(body),
                // The connection closed before the answer, or the peer takes
                // no more asks just now. It is asked again.
                None | Some(Outcome::Later(_)) => continue,
                Some(_) => None,
            };
            // An answer of another form is no answer, and asking again
            // brings no other. The change is stated without it.
            match body.and_then(|body| decode_heads(body).ok()) {
                Some(heads) => {
                    parting.wrote = Some(heads.get(&parting.root).copied().unwrap_or(0));
                }
                None => parting.is_deaf = true,
            }
        }
    }

    pub(super) fn answer_access(&mut self, answer: &Result<(), String>) {
        for reply in self.access_asked.drain(..) {
            drop(reply.send(answer.clone()));
        }
    }

    /// Notes that a root of this store's owner is held by a node of another
    /// principal from now on, when the grant to `holder` is the first that
    /// makes it so. Returns the thing then.
    ///
    /// Whoever is given a root gets every entry under it. So the root is not
    /// given while a row under it has an entry from when the row named a
    /// parent outside the root, or none under it: the holder would read what
    /// was written of the row at that time.
    ///
    /// A write takes its place under the lock that this holds, and a row
    /// under a root that is lent keeps its parents there
    /// ([`crate::places`]). So each write either was looked at here, or sees
    /// the root as lent.
    ///
    /// # Errors
    ///
    /// Returns how many rows of which types keep the root from being given.
    fn lend(
        &self,
        change: &AccessChange,
        root: Root,
        holder: &Holder,
    ) -> Result<Option<ThingId>, String> {
        let Root::Thing(thing) = root else {
            return Ok(None);
        };
        let node = self.net.node();
        // While somebody else holds the root, no write moves a row out from
        // under it, so there is nothing to find that the first grant did not.
        if node
            .is_held_outside(&root)
            .map_err(|error| error.to_string())?
        {
            return Ok(None);
        }
        let own = node
            .designated(&self.owner)
            .map_err(|error| error.to_string())?;
        let is_own = match holder {
            Holder::Node(id) => {
                own.is_some_and(|own| own.members().iter().any(|member| member.node == *id))
            }
            Holder::Principal(principal) => *principal == self.owner,
        };
        if is_own {
            return Ok(None);
        }
        let places = locked(&self.places);
        let mut counts = self.counting.counts.write();
        let mut astray = counts.astray(&thing);
        places.astray(Under::Thing(thing), &mut astray);
        if astray.is_empty() {
            counts.lend(thing, true);
            return Ok(Some(thing));
        }
        drop(counts);
        drop(places);
        let rows: usize = astray.values().map(HashSet::len).sum();
        let by_type: Vec<String> = astray
            .iter()
            .map(|(ty, rows)| format!("{} {ty}", rows.len()))
            .collect();
        let (ty, id) = &change.root;
        Err(format!(
            "{ty} {id} is not given: {rows} rows under its root have a change from a time when \
             the row named a parent outside that root, or none under it ({}). A server that \
             is given the root gets every change under it, and so these too, also when the row \
             was removed since or names its first parent again. Nothing takes a change out \
             from under a root yet, so no server of another principal can be given this row",
            by_type.join(", ")
        ))
    }

    /// Has the node walk a root that a holder is to write under, and states
    /// the grant when there is one to state.
    fn write_grant(
        &mut self,
        root: Root,
        access: Access,
        grant: Option<Grant>,
    ) -> Result<(), String> {
        let hub = self.net.hub_mut();
        // What a holder writes comes back by a walk, and a node walks the
        // roots that it was told to copy. Of its own root it copies all.
        let walked = hub.node().wants(&root).map_err(|error| error.to_string())?;
        let is_walked = walked.count() > 0;
        if access == Access::Write && !is_walked {
            hub.own(|node| node.want(root, [myko_entry::Part::All]))
                .map_err(|error| format!("the root is not walked: {error}"))?;
        }
        if let Some(grant) = grant {
            hub.own(|node| node.state(root, Statement::Grant(grant)))
                .map_err(|error| format!("the grant was not written: {error:?}"))?;
        }
        Ok(())
    }

    fn change_one(&mut self, change: &AccessChange) -> Result<(), String> {
        let Planned {
            root,
            holder,
            scope,
            removes,
            stands,
            ..
        } = self.plan(change)?;
        if let Some(access) = change.access {
            // Before anything is written for the grant.
            let lent = if stands {
                None
            } else {
                self.lend(change, root, &holder)?
            };
            let grant = (!stands).then_some(Grant {
                holder,
                access,
                scope,
                not_before: None,
                not_after: None,
            });
            let written = self.write_grant(root, access, grant);
            if written.is_err()
                && let Some(thing) = lent
            {
                // Nobody else holds the root after all.
                self.counting.counts.write().lend(thing, false);
            }
            written?;
        }
        let hub = self.net.hub_mut();
        // The new grant is stated first, so that the holder is at no time
        // without one.
        for (id, _) in removes {
            remove(hub, root, id)?;
        }
        Ok(())
    }

    /// Hands the rows that peers changed to whoever shows them, each as the
    /// node shows it now. A type with no path to a root type is never among
    /// them, whatever a peer wrote.
    pub(super) fn show_peer_rows(&mut self) -> Result<(), JournalError> {
        let mut rows = std::mem::take(&mut self.counting.touched);
        if !self.net.is_joined() {
            // Nobody shows them. The load does, at the next start.
            self.again.clear();
            self.reshown.clear();
            self.taken_back.clear();
            return Ok(());
        }
        let mut back = std::mem::take(&mut self.taken_back);
        back.extend(
            self.again
                .extract_if(.., |row| self.refused_rows.contains(row)),
        );
        let back = self.stored(back)?;
        if !back.is_empty() {
            self.gate.net.show(back);
        }
        for row in std::mem::take(&mut self.again) {
            let home = self.counting.counts.read().home(&row);
            if let (Some(root), Some(origin)) = (home, item_origin(&row.0)) {
                rows.insert((root, TypeName::new(origin.package, &row.0, 0), row.1));
            }
        }
        for root in std::mem::take(&mut self.reshown) {
            for (ty, subject) in self.net.node().subjects(root)? {
                if let Subject::Entity(id) = subject
                    && &*ty.package != CONTROL
                {
                    rows.insert((root, ty.plain(), Arc::clone(id)));
                }
            }
        }
        if rows.is_empty() {
            return Ok(());
        }
        let mut events = Vec::new();
        let mut seen: Option<(Root, Looked<'_>)> = None;
        let node = self.net.node();
        for (root, ty, id) in rows {
            if matches!(root, Root::Principal(_))
                || !matches!(type_kind(&ty.name), TypeKind::Shared(_))
                || self
                    .counting
                    .counts
                    .read()
                    .home(&(Arc::clone(&ty.name), Arc::clone(&id)))
                    != Some(root)
            {
                continue;
            }
            if seen.as_ref().is_none_or(|(of, _)| *of != root) {
                let of = Looked {
                    packages: &self.packages,
                    held: &self.packages_held,
                    kept: &self.kept,
                    is_ours: node.owner_of(&root)? == Some(self.owner),
                    wanted: super::wanted_of(node, &root)?,
                };
                seen = Some((root, of));
            }
            let Some((_, seen)) = &seen else {
                continue;
            };
            let removed = || {
                let item = serde_json::json!({ "id": &*id });
                let mut event = MEvent::set_from_value(&ty.name, item, &self.source);
                event.change_type = MEventType::DEL;
                event
            };
            if !seen.shows(&ty) {
                events.push(removed());
                continue;
            }
            let found = seen.row(node, root, &ty, &id).map_err(failed)?;
            match found.row {
                Some(Ok(row)) => {
                    events.push(MEvent::set_from_value(&found.ty.name, row, &self.source));
                }
                Some(Err(why)) => {
                    tracing::debug!(r#type = %ty.name, %id, ?why, "a row of a peer is not shown");
                }
                None => events.push(removed()),
            }
        }
        if !events.is_empty() {
            self.gate.net.show(events);
        }
        Ok(())
    }

    /// Each of `rows` as the store holds it now: a SET with its fields, or a
    /// DEL for one that it does not hold or does not show.
    fn stored(&self, rows: BTreeSet<RowKey>) -> Result<Vec<MEvent>, JournalError> {
        let node = self.net.node();
        let mut events = Vec::new();
        for (name, id) in rows {
            let removed = || {
                let item = serde_json::json!({ "id": &*id });
                let mut event = MEvent::set_from_value(&name, item, &self.source);
                event.change_type = MEventType::DEL;
                event
            };
            // A row that is not under a shared root is under the private one,
            // if the store holds it at all.
            let home = self
                .counting
                .counts
                .read()
                .home(&(Arc::clone(&name), Arc::clone(&id)));
            let home = home.or_else(|| self.counting.roots.first().copied());
            let (Some(root), Some(origin)) = (home, item_origin(&name)) else {
                events.push(removed());
                continue;
            };
            let ty = TypeName::new(origin.package, &name, 0);
            let seen = Looked {
                packages: &self.packages,
                held: &self.packages_held,
                kept: &self.kept,
                is_ours: node.owner_of(&root)? == Some(self.owner),
                wanted: super::wanted_of(node, &root)?,
            };
            let row = if seen.shows(&ty) {
                seen.row(node, root, &ty, &id).map_err(failed)?.row
            } else {
                None
            };
            events.push(match row {
                Some(Ok(row)) => MEvent::set_from_value(&name, row, &self.source),
                _ => removed(),
            });
        }
        Ok(events)
    }

    /// Keeps what the owners' nodes said of the roots that this node may read
    /// no more, and logs each row that this node changed there in vain. A
    /// root that is copied again is no longer among them: the statements say
    /// from then on which change counts.
    fn note_gone(&mut self) -> Result<(), JournalError> {
        let node = self.net.node();
        let mut edits = Vec::new();
        for (root, taken) in self.offers.gone() {
            if self.gone.get(root) == Some(taken) {
                continue;
            }
            tracing::warn!(%root, "the owner of a root lets this node read it no more. Nothing of the root is shown");
            for (ty, id) in not_taken(node, root, *taken)? {
                tracing::warn!(
                    r#type = %ty,
                    %id,
                    %root,
                    "a change that this node wrote under a root of somebody else does not count: \
                     the owner took the access away before a node of the owner had the change. \
                     The change stays in the journal"
                );
            }
            edits.push((*root, Some(*taken)));
        }
        for root in self.gone.keys() {
            if node.copies(root)? {
                edits.push((*root, None));
            }
        }
        for (root, taken) in edits {
            match taken {
                Some(taken) => self.gone.insert(root, taken),
                None => self.gone.remove(&root),
            };
            self.gone_notes.push(crate::forms::gone_note(&root, taken));
            self.health_due = true;
        }
        Ok(())
    }

    /// Says what the node knows of its peers and of the roots it copies.
    pub(super) fn say_health(&self) -> Result<(), JournalError> {
        let hub = self.net.hub();
        let node = hub.node();
        let mut health = NetworkHealth {
            on: self.net.is_joined(),
            key: Some(node.key().to_string()),
            address: self.net.address(),
            ..NetworkHealth::default()
        };
        let connected: BTreeSet<_> = hub.connected().collect();
        for peer in hub.peers().map_err(|stopped| stopped.0)? {
            health.peers.push(PeerHealth {
                key: peer.key.to_string(),
                connected: connected.contains(&peer.key),
                ..PeerHealth::default()
            });
        }
        for root in node.roots()? {
            if !matches!(root, Root::Thing(_)) {
                continue;
            }
            let own = node.owner_of(&root)? == Some(self.owner);
            let gone = self.gone.get(&root).filter(|_| !own);
            let mut not_counted = BTreeSet::new();
            if let Some(taken) = gone {
                let why = "the owner of the root took the access away before a node of the owner \
                           had it";
                for (ty, id) in not_taken(node, &root, *taken)? {
                    not_counted.insert(format!("{ty} {id}: {why}"));
                }
            }
            for out in self.counting.counts.read().own_out() {
                if out.root == root {
                    let (ty, id) = &out.row;
                    not_counted.insert(format!("{ty} {id}: {}", self.why_out(&out.entry)));
                }
            }
            health.roots.push(RootHealth {
                root: root.to_string(),
                root_type: node.thing_type(&root)?.map(|ty| ty.name.to_string()),
                own,
                complete: own,
                reason: gone.map(|_| "its owner lets this node read it no more".to_owned()),
                withdrawn: gone.is_some(),
                not_counted: not_counted.into_iter().collect(),
                ..RootHealth::default()
            });
        }
        self.gate.net.set_health(health);
        Ok(())
    }
}

/// States that the statement `id` under the root is withdrawn. What its
/// holder wrote until now stays as it is.
fn remove<J: Journal + Send + 'static>(
    hub: &mut StoreHub<J>,
    root: Root,
    id: EntryId,
) -> Result<(), String> {
    let own = ChainId::of(&hub.node().key(), &root);
    let mut last = Vec::new();
    let chains = hub.node().journal().below().chains();
    for chain in chains.map_err(|error| error.to_string())? {
        let under = hub.node().root_of(&chain).map_err(|e| e.to_string())?;
        if under != Some(root) || chain == own {
            continue;
        }
        let head = hub.node().head(&chain).map_err(|e| e.to_string())?;
        if let HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } = head {
            last.push(head);
        }
    }
    let removal = Removal::new(Removed::Statement(id), last)
        .ok_or_else(|| "two heads name one chain".to_owned())?;
    hub.own(|node| node.state(root, Statement::Removal(removal)))
        .map(drop)
        .map_err(|error| format!("the removal was not written: {error:?}"))
}

/// The rows that this node changed under the root after entry `taken` of its
/// chain there, each once by the name of its type and its id.
fn not_taken<J: Journal>(
    node: &StoreNode<J>,
    root: &Root,
    taken: u64,
) -> Result<BTreeSet<RowKey>, JournalError> {
    let chain = ChainId::of(&node.key(), root);
    let mut rows = BTreeSet::new();
    let mut next = taken.checked_add(1).and_then(Sequence::new);
    while let Some(number) = next {
        let records = node.journal().at(&chain, number)?;
        if records.is_empty() {
            break;
        }
        for record in records {
            let Delivery::Full(entry) = record.delivery() else {
                continue;
            };
            if let Ok(Opened::Content(Content::Change(change))) = entry.open()
                && &*change.ty.package != CONTROL
                && let Subject::Entity(id) = &change.subject
            {
                rows.insert((Arc::clone(&change.ty.name), Arc::clone(id)));
            }
        }
        next = number.get().checked_add(1).and_then(Sequence::new);
    }
    Ok(rows)
}

/// What a change of access is for: the whole root, or one type.
fn scope_of(change: &AccessChange) -> Result<Scope, String> {
    let Some(name) = &change.only else {
        return Ok(Scope::Root);
    };
    let origin = item_origin(name).ok_or_else(|| format!("this build has no type {name}"))?;
    Ok(Scope::Type(TypeName::new(origin.package, name, 0)))
}

fn same_scope(one: &Scope, two: &Scope) -> bool {
    match (one, two) {
        (Scope::Root, Scope::Root) => true,
        (Scope::Type(one), Scope::Type(two)) => one.is_same_type(two),
        _ => false,
    }
}
