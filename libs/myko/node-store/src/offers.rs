//! What nodes let each other read, said over the hub.
//!
//! A node copies a root that it did not found only when it asks for it, and
//! it can only ask for one that it knows of. So each node tells each peer of
//! the settings which roots that peer may read, and which parts of them, by
//! the statements it holds. It says so again whenever that changes. Whoever
//! hears it asks for exactly those parts and shows them, and stops when a
//! later word leaves a root out.
//!
//! What is said is a hint and no right. A node that asks for more than the
//! statements let it read is given nothing by the node it asks.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use myko_entry::{Malformed, Part, PublicKey, Reader, Root, Scope, Signer, TypeName, Writer};
use myko_journal::{Journal, JournalError};
use myko_node::Node;
use myko_peer::{About, Hub, Limit};

/// The kind of the message, as the hub names kinds.
pub const KIND: &str = "myko/roots/1";

/// What one node lets another read: the parts of each root.
pub type Offer = BTreeMap<Root, BTreeSet<Part>>;

/// The bytes of an offer. A part that names one subject is left out, since
/// nobody is given a root for one row yet.
pub fn encode(offer: &Offer) -> Vec<u8> {
    let mut writer = Writer::new(KIND);
    let roots: Vec<_> = offer.iter().collect();
    writer.list(&roots, |writer, (root, parts)| {
        writer.text(&root.to_string());
        let parts: Vec<_> = parts.iter().filter(|part| is_sent(part)).collect();
        writer.list(&parts, |writer, part| match part {
            Part::Of(Scope::Type(ty)) => {
                writer.tag(2).text(&ty.package).text(&ty.name);
            }
            Part::Of(Scope::Root) => {
                writer.tag(1);
            }
            _ => {
                writer.tag(0);
            }
        });
    });
    writer.finish()
}

const fn is_sent(part: &Part) -> bool {
    matches!(part, Part::All | Part::Of(Scope::Root | Scope::Type(_)))
}

/// Reads what [`encode`] wrote.
///
/// # Errors
///
/// Refuses bytes in any other form.
pub fn decode(bytes: &[u8]) -> Result<Offer, Malformed> {
    let mut reader = Reader::new(bytes, KIND)?;
    let roots = reader.list("the roots", |reader| {
        let root = Root::parse(reader.text("the root")?)?;
        let parts = reader.list("the parts", |reader| {
            Ok(match reader.tag("the part")? {
                0 => Part::All,
                1 => Part::Of(Scope::Root),
                2 => {
                    let package = reader.text("the package")?;
                    let name = reader.text("the type")?;
                    Part::Of(Scope::Type(TypeName::new(package, name, 0)))
                }
                tag => return Err(Malformed::UnknownTag { what: "part", tag }),
            })
        })?;
        Ok((root, parts.into_iter().collect()))
    })?;
    reader.finish()?;
    Ok(roots.into_iter().collect())
}

/// Whether one of `parts` holds the rows of `ty`.
pub fn covers<'a>(parts: impl IntoIterator<Item = &'a Part>, ty: &TypeName) -> bool {
    parts.into_iter().any(|part| match part {
        Part::All | Part::Of(Scope::Root) => true,
        Part::Of(Scope::Type(covered)) => covered.is_same_type(ty),
        _ => false,
    })
}

/// What peers said, as the handler in the hub hears it.
#[derive(Default)]
struct Heard {
    by: BTreeMap<PublicKey, Offer>,
    /// The peers that said something since it was last followed.
    fresh: BTreeSet<PublicKey>,
}

/// What changed when the word of peers was followed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Followed {
    /// Roots whose parts are others now, or that are copied from now on. What
    /// is shown of them is to be read again.
    pub changed: BTreeSet<Root>,
    /// Roots that are no longer copied. Nothing of them is to be shown.
    pub dropped: BTreeSet<Root>,
}

impl Followed {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.dropped.is_empty()
    }
}

/// Both directions of the word between this node and its peers.
#[derive(Default)]
pub struct Offers {
    heard: Rc<RefCell<Heard>>,
    /// What each peer was told last, while it is connected.
    told: BTreeMap<PublicKey, Offer>,
    /// What each peer is asked about.
    about: BTreeMap<PublicKey, BTreeSet<Root>>,
    /// Whether what peers may read can have changed since they were told.
    is_due: bool,
    /// The roots that a peer is told of no more, though it may still read
    /// them: the statement that ends that is written once the peer has
    /// heard.
    parting: BTreeMap<PublicKey, BTreeSet<Root>>,
}

impl Offers {
    /// Has the hub hear the word of peers. It is called once for each hub,
    /// before a peer connects.
    pub fn listen<J: Journal, S: Signer>(&mut self, hub: &mut Hub<J, S>) {
        let heard = Rc::clone(&self.heard);
        hub.on(
            KIND,
            Limit::NONE,
            Box::new(move |_, peer, body| {
                // What does not read is no word. The peer is not cut for it.
                if let Ok(offer) = decode(body) {
                    let mut heard = heard.borrow_mut();
                    heard.by.insert(*peer, offer);
                    heard.fresh.insert(*peer);
                }
                Ok(Vec::new())
            }),
        );
        // A new hub has no connection, so every peer is told again.
        self.told.clear();
        self.is_due = true;
    }

    /// Notes that what a peer may read can be other now: a statement was
    /// stored, or a peer connected.
    pub const fn due(&mut self) {
        self.is_due = true;
    }

    /// Forgets what a peer was told, when its connection is gone.
    pub fn closed(&mut self, peer: &PublicKey) {
        self.told.remove(peer);
    }

    /// What a peer is told that it may read now.
    fn offer_for<J: Journal, S: Signer>(
        &self,
        hub: &Hub<J, S>,
        peer: &PublicKey,
    ) -> Result<Offer, JournalError> {
        let parting = self.parting.get(peer);
        let mut offer = Offer::new();
        for root in hub.node().roots()?.into_iter().filter(is_thing) {
            if parting.is_some_and(|parting| parting.contains(&root)) {
                continue;
            }
            let parts: BTreeSet<_> = hub.node().readable(&root, peer)?.into_iter().collect();
            if parts.iter().any(is_sent) {
                offer.insert(root, parts);
            }
        }
        Ok(offer)
    }

    /// Asks a peer to take the word that it may read `root` no more, before
    /// the statement that ends it is written. A hub cuts a peer that may read
    /// nothing and tells it nothing, so this is the last that the peer hears
    /// of the root. Gives the number of the ask, whose answer says that the
    /// peer heard, and `None` when the peer is not connected or takes no ask
    /// now.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal failed.
    pub fn part<J: Journal, S: Signer>(
        &mut self,
        hub: &mut Hub<J, S>,
        peer: &PublicKey,
        root: Root,
    ) -> Result<Option<u64>, JournalError> {
        if !hub.is_named(peer) {
            return Ok(None);
        }
        self.parting.entry(*peer).or_default().insert(root);
        let offer = self.offer_for(hub, peer)?;
        let ask = hub.ask(peer, KIND, encode(&offer));
        if ask.is_some() {
            self.told.insert(*peer, offer);
        } else {
            self.parted(peer, &root);
        }
        Ok(ask)
    }

    /// Notes that the statement was written, or will not be. From now on
    /// what the node holds says whether the peer may read the root.
    pub fn parted(&mut self, peer: &PublicKey, root: &Root) {
        if let Some(parting) = self.parting.get_mut(peer) {
            parting.remove(root);
            if parting.is_empty() {
                self.parting.remove(peer);
            }
        }
        self.is_due = true;
    }

    /// Tells each connected peer of the settings what it may read, when that
    /// is other than what it was told.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal failed.
    pub fn tell<J: Journal, S: Signer>(&mut self, hub: &mut Hub<J, S>) -> Result<(), JournalError> {
        if !std::mem::take(&mut self.is_due) {
            return Ok(());
        }
        let peers: Vec<_> = hub.connected().filter(|peer| hub.is_named(peer)).collect();
        if peers.is_empty() {
            return Ok(());
        }
        for peer in peers {
            let offer = self.offer_for(hub, &peer)?;
            if self.told.get(&peer) == Some(&offer) {
                continue;
            }
            if hub.tell(&peer, KIND, encode(&offer)) {
                self.told.insert(peer, offer);
            } else {
                // The peer takes no word now. The next round tries again.
                self.is_due = true;
            }
        }
        Ok(())
    }

    /// Does what peers said: asks for the parts that they let this node read,
    /// stops copying what none of them offers any more, and asks each peer
    /// about the roots that it offers.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal failed.
    pub fn follow<J: Journal, S: Signer>(
        &mut self,
        hub: &mut Hub<J, S>,
    ) -> Result<Followed, JournalError> {
        let fresh = std::mem::take(&mut self.heard.borrow_mut().fresh);
        let mut followed = Followed::default();
        if fresh.is_empty() {
            return Ok(followed);
        }
        let heard = Rc::clone(&self.heard);
        let heard = heard.borrow();
        // A word counts only from a peer that the settings name.
        let said: BTreeMap<_, _> = heard
            .by
            .iter()
            .filter(|(peer, _)| hub.is_named(peer))
            .collect();
        let mut offered: Offer = Offer::new();
        for offer in said.values() {
            for (root, parts) in *offer {
                if is_thing(root) && !founded(hub.node(), root)? {
                    offered
                        .entry(*root)
                        .or_default()
                        .extend(parts.iter().cloned());
                }
            }
        }
        for peer in fresh.iter().filter(|peer| said.contains_key(peer)) {
            // What a peer offered before and leaves out now. After a start
            // that is every root whose owner the peer speaks for.
            let before = self.about.get(peer).cloned().unwrap_or_default();
            let mut sourced = before;
            for root in hub.node().roots()?.into_iter().filter(is_thing) {
                if hub.node().wants(&root)?.next().is_some()
                    && hub.node().readable(&root, peer)?.contains(&Part::All)
                {
                    sourced.insert(root);
                }
            }
            for root in sourced {
                if !offered.contains_key(&root) && !founded(hub.node(), &root)? {
                    hub.own(|node| node.stop_copying(root))?;
                    followed.dropped.insert(root);
                }
            }
        }
        for (root, parts) in &offered {
            let wanted: BTreeSet<Part> = hub.node().wants(root)?.cloned().collect();
            let parts: BTreeSet<Part> = parts.iter().map(Part::plain).collect();
            if wanted != parts {
                hub.own(|node| node.want(*root, parts))?;
                followed.changed.insert(*root);
            }
        }
        for (peer, offer) in said {
            let roots: BTreeSet<Root> = offer.keys().copied().filter(is_thing).collect();
            if self.about.get(peer) != Some(&roots) {
                hub.name(*peer, About::Roots(roots.clone()));
                self.about.insert(*peer, roots);
            }
        }
        Ok(followed)
    }
}

const fn is_thing(root: &Root) -> bool {
    matches!(root, Root::Thing(_))
}

/// Whether this node founded the root, so that it copies all of it whatever
/// anybody says.
fn founded<J: Journal, S: Signer>(node: &Node<J, S>, root: &Root) -> Result<bool, JournalError> {
    Ok(node.readable(root, &node.key())?.contains(&Part::All))
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::collections::BTreeSet;

    use myko_entry::{Malformed, NodeId, Part, PublicKey, Root, Scope, TypeName};

    use super::{Offer, covers, decode, encode};

    #[test]
    fn an_offer_reads_as_it_was_written() -> Result<(), Malformed> {
        let hash = NodeId::of_first_key(&PublicKey::Ed25519([7; 32])).to_string();
        let root = Root::parse(&hash.replacen("node", "thing", 1))?;
        let ty = TypeName::new("one", "Row", 0);
        let mut offer = Offer::new();
        offer.insert(
            root,
            BTreeSet::from([Part::Of(Scope::Root), Part::Of(Scope::Type(ty.clone()))]),
        );
        assert_eq!(decode(&encode(&offer))?, offer);
        assert!(covers(offer.values().flatten(), &ty));
        assert!(decode(b"no offer").is_err());
        Ok(())
    }

    #[test]
    fn a_part_of_one_type_covers_no_other() {
        let one = TypeName::new("one", "Row", 0);
        let other = TypeName::new("one", "Other", 0);
        let parts = [Part::Of(Scope::Type(one.clone()))];
        assert!(covers(&parts, &one));
        assert!(!covers(&parts, &other));
        assert!(covers(&[Part::All], &other));
    }
}
