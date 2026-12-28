//! The store's thread as a node among others.
//!
//! One round: the peers are heard, what they said they let this node read is
//! followed, changes of access are stated, all of it is counted and stored in
//! the commit of the round, and only then is anything sent. After that the
//! rows that peers changed are handed to whoever shows them.

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    item::{SharedAt, TypeKind, item_origin, type_kind},
    server::{NetworkHealth, PeerHealth, RootHealth},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    CONTROL, ChainId, Grant, Holder, NodeId, PublicKey, Removal, Removed, Root, Scope, Signer as _,
    Statement, Subject, TypeName,
};
use myko_journal::{Journal, JournalError};
use myko_node::HeadReading;
use myko_peer::Event;

use super::{Gate, Looked, NodeKey, StoreHub, Worker};
use crate::{
    grouped::Shared,
    net::{AccessChange, Asked, Asks, Driver, JoinFor, Net, Start, To},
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

/// A removal of access that waits until the peer has heard that it may read
/// the root no more.
pub(super) struct Parting {
    change: AccessChange,
    reply: Reply,
    peer: PublicKey,
    root: Root,
    ask: u64,
    since: Instant,
    is_heard: bool,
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
        Some(driver.rest())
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
        if !followed.is_empty() {
            self.soon = true;
            self.reshown.extend(followed.changed);
            self.reshown.extend(followed.dropped);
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
        let mut is_changed = stated;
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
                Event::Answered { peer, ask, .. } => self.heard_parting(&peer, Some(ask)),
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
            match self.part(&change) {
                Ok(Some((peer, root, ask))) => {
                    self.parting.push(Parting {
                        change,
                        reply,
                        peer,
                        root,
                        ask,
                        since: Instant::now(),
                        is_heard: false,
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
        let limit = crate::net::part_wait();
        let is_over = |parting: &Parting| {
            parting.is_heard || limit.is_some_and(|limit| parting.since.elapsed() >= limit)
        };
        let (over, waiting) = std::mem::take(&mut self.parting)
            .into_iter()
            .partition(is_over);
        self.parting = waiting;
        for parting in over {
            self.offers.parted(&parting.peer, &parting.root);
            match self.change_one(&parting.change) {
                Ok(()) => self.access_asked.push(parting.reply),
                Err(why) => drop(parting.reply.send(Err(why))),
            }
        }
    }

    /// Tells a node that it may read a root no more, when `change` takes its
    /// last grant under the root and it is connected. The removal is stated
    /// once it has heard: afterwards the hub tells it nothing.
    fn part(&mut self, change: &AccessChange) -> Result<Option<(PublicKey, Root, u64)>, String> {
        let (None, To::Node(peer)) = (change.access, &change.to) else {
            return Ok(None);
        };
        if !self.net.is_joined() || !self.net.hub().connected().any(|key| key == *peer) {
            return Ok(None);
        }
        let root = self.counting.counts.read().home(&change.root);
        let Some(root @ Root::Thing(_)) = root else {
            return Ok(None);
        };
        let holder = Holder::Node(NodeId::of_first_key(peer));
        let scope = scope_of(change)?;
        let hub = self.net.hub_mut();
        let standing = hub.node().grants(&root).map_err(|e| e.to_string())?;
        let mut held = standing.iter().filter(|(_, grant)| grant.holder == holder);
        let is_last =
            held.clone().count() > 0 && held.all(|(_, grant)| same_scope(&grant.scope, &scope));
        if !is_last {
            return Ok(None);
        }
        let ask = self
            .offers
            .part(hub, peer, root)
            .map_err(|e| e.to_string())?;
        Ok(ask.map(|ask| (*peer, root, ask)))
    }

    /// Notes that a peer heard that it may read a root no more, or is gone.
    fn heard_parting(&mut self, peer: &PublicKey, ask: Option<u64>) {
        for parting in &mut self.parting {
            if parting.peer == *peer && ask.is_none_or(|ask| ask == parting.ask) {
                parting.is_heard = true;
                self.soon = true;
            }
        }
    }

    pub(super) fn answer_access(&mut self, answer: &Result<(), String>) {
        for reply in self.access_asked.drain(..) {
            drop(reply.send(answer.clone()));
        }
    }

    fn change_one(&mut self, change: &AccessChange) -> Result<(), String> {
        let (ty, id) = &change.root;
        if type_kind(ty) != TypeKind::Shared(SharedAt::Root) {
            return Err(format!("{ty} is no root type"));
        }
        let root = self.counting.counts.read().home(&change.root);
        let Some(root @ Root::Thing(_)) = root else {
            return Err(format!("the store holds no {ty} {id}"));
        };
        let holder = match change.to {
            To::Node(key) => Holder::Node(NodeId::of_first_key(&key)),
            To::Principal(principal) => Holder::Principal(principal),
        };
        let scope = scope_of(change)?;
        let hub = self.net.hub_mut();
        let standing = hub
            .node()
            .grants(&root)
            .map_err(|error| error.to_string())?;
        let same = |grant: &Grant| grant.holder == holder && same_scope(&grant.scope, &scope);
        let Some(access) = change.access else {
            for (id, _) in standing.iter().filter(|(_, grant)| same(grant)) {
                // What the holder wrote until now stays as it is.
                let mut last = Vec::new();
                for chain in hub
                    .node()
                    .journal()
                    .below()
                    .chains()
                    .map_err(|e| e.to_string())?
                {
                    let under = hub.node().root_of(&chain).map_err(|e| e.to_string())?;
                    let own = ChainId::of(&hub.node().key(), &root);
                    if under != Some(root) || chain == own {
                        continue;
                    }
                    let head = hub.node().head(&chain).map_err(|e| e.to_string())?;
                    if let HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } =
                        head
                    {
                        last.push(head);
                    }
                }
                let removal = Removal::new(Removed::Statement(*id), last)
                    .ok_or_else(|| "two heads name one chain".to_owned())?;
                hub.own(|node| node.state(root, Statement::Removal(removal)))
                    .map_err(|error| format!("the removal was not written: {error:?}"))?;
            }
            return Ok(());
        };
        // What a holder writes comes back by a walk, and a node walks the
        // roots that it was told to copy. Of its own root it copies all.
        let walked = hub.node().wants(&root).map_err(|error| error.to_string())?;
        let is_walked = walked.count() > 0;
        if access == myko_entry::Access::Write && !is_walked {
            hub.own(|node| node.want(root, [myko_entry::Part::All]))
                .map_err(|error| format!("the root is not walked: {error}"))?;
        }
        if standing
            .iter()
            .any(|(_, grant)| same(grant) && grant.access == access)
        {
            return Ok(());
        }
        let grant = Grant {
            holder,
            access,
            scope,
            not_before: None,
            not_after: None,
        };
        hub.own(|node| node.state(root, Statement::Grant(grant)))
            .map(drop)
            .map_err(|error| format!("the grant was not written: {error:?}"))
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
            return Ok(());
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
            health.roots.push(RootHealth {
                root: root.to_string(),
                root_type: node.thing_type(&root)?.map(|ty| ty.name.to_string()),
                own,
                complete: own,
                ..RootHealth::default()
            });
        }
        self.gate.net.set_health(health);
        Ok(())
    }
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
