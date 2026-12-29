//! What nodes let each other read and write, said over the hub.
//!
//! A node copies a root that it did not found only when it asks for it, and
//! it can only ask for one that it knows of. So each node tells each peer of
//! the settings which roots that peer may read, and which parts of them, by
//! the statements it holds. It says so again whenever that changes. Whoever
//! hears it asks for exactly those parts and shows them, and stops when a
//! later word leaves a root out.
//!
//! The word also says what the peer may write under each root, and names the
//! grant for each part of it. A node writes under a root of somebody else
//! only by a grant that the last word of a peer names and that the node
//! holds itself. Until it holds that grant, it writes nothing there. So a
//! word that comes before the statements lets no write rest on a grant that
//! the owner has taken away already. That is also how the owner
//! of a root stops a holder before it takes a right to write away: it asks
//! the holder to take a word without that right, the holder answers with the
//! last entry that it wrote under the root, and the owner writes the removal
//! once it has that entry. So nothing that the holder was answered for is cut
//! by the removal. A holder that does not answer in time is cut as it is.
//!
//! A node also tells a peer of the roots that the peer might read once and
//! may read nothing of now. The hub tells such a peer nothing of a root, so
//! this is how a node that was away learns that its access is gone. With each
//! such root goes the number of the last entry of the peer's own chain there
//! that the teller took, so that the peer knows what it wrote in vain. A peer
//! is told of no root that no statement ever let it read.
//!
//! What is said is a hint and no right. A node that asks for more than the
//! statements let it read is given nothing by the node it asks, and what a
//! node writes without a grant is accepted by nobody.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use myko_entry::{
    ChainId, EntryId, Malformed, NodeId, Part, PublicKey, Reader, Root, Scope, Sequence, Signer,
    Subject, TypeName, Writer,
};
use myko_journal::{Journal, JournalError};
use myko_node::{HeadReading, Node, Verdict};
use myko_peer::{About, Hub, Limit};

/// The kind of the message, as the hub names kinds.
pub const KIND: &str = "myko/roots/1";

/// The kind of the answer to an ask of that kind.
const HEADS: &str = "myko/roots-heads/1";

/// What one node lets another read: the parts of each root.
pub type Offer = BTreeMap<Root, BTreeSet<Part>>;

/// What one node says to another of what that one may read and write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Word {
    pub offer: Offer,
    /// What the peer may write under the roots of the offer, and the grant
    /// that lets it write each part. A root that is not here is one that it
    /// may write nothing under.
    pub writes: BTreeMap<Root, Vec<Told>>,
    /// The roots that the peer might read once and may read nothing of now.
    /// With each goes the number of the last entry of the peer's own chain
    /// under the root that the teller took, and 0 when it took none.
    pub gone: BTreeMap<Root, u64>,
    /// The roots that the answer is to name the last entry for that the peer
    /// wrote there.
    pub heads: BTreeSet<Root>,
}

/// A grant that lets a peer write, and what it covers.
pub type Told = (EntryId, Scope);

fn write_scope(writer: &mut Writer, scope: &Scope) {
    match scope {
        Scope::Type(ty) => {
            writer.tag(2).text(&ty.package).text(&ty.name);
        }
        _ => {
            writer.tag(1);
        }
    }
}

fn read_scope(reader: &mut Reader<'_>) -> Result<Option<Scope>, Malformed> {
    Ok(match reader.tag("the part")? {
        0 => None,
        1 => Some(Scope::Root),
        2 => {
            let package = reader.text("the package")?;
            let name = reader.text("the type")?;
            Some(Scope::Type(TypeName::new(package, name, 0)))
        }
        tag => return Err(Malformed::UnknownTag { what: "part", tag }),
    })
}

/// The bytes of a word. A part or a scope that names one subject is left out,
/// since nobody is given a root for one row yet.
pub fn encode(word: &Word) -> Vec<u8> {
    let mut writer = Writer::new(KIND);
    let roots: Vec<_> = word.offer.iter().collect();
    writer.list(&roots, |writer, (root, parts)| {
        writer.text(&root.to_string());
        let parts: Vec<_> = parts.iter().filter(|part| is_sent(part)).collect();
        writer.list(&parts, |writer, part| match part {
            Part::Of(scope) => write_scope(writer, scope),
            _ => {
                writer.tag(0);
            }
        });
    });
    let written: Vec<_> = word.writes.iter().collect();
    writer.list(&written, |writer, (root, told)| {
        writer.text(&root.to_string());
        let told: Vec<_> = told.iter().filter(|(_, scope)| is_told(scope)).collect();
        writer.list(&told, |writer, (grant, scope)| {
            writer.text(&grant.to_string());
            write_scope(writer, scope);
        });
    });
    let gone: Vec<_> = word.gone.iter().collect();
    writer.list(&gone, |writer, (root, taken)| {
        writer.text(&root.to_string()).u64(**taken);
    });
    let heads: Vec<_> = word.heads.iter().collect();
    writer.list(&heads, |writer, root| {
        writer.text(&root.to_string());
    });
    writer.finish()
}

const fn is_sent(part: &Part) -> bool {
    matches!(part, Part::All | Part::Of(Scope::Root | Scope::Type(_)))
}

const fn is_told(scope: &Scope) -> bool {
    matches!(scope, Scope::Root | Scope::Type(_))
}

/// Reads what [`encode`] wrote.
///
/// # Errors
///
/// Refuses bytes in any other form.
pub fn decode(bytes: &[u8]) -> Result<Word, Malformed> {
    let mut reader = Reader::new(bytes, KIND)?;
    let root = |reader: &mut Reader<'_>| Root::parse(reader.text("the root")?);
    let offer = reader.list("the roots", |reader| {
        let root = root(reader)?;
        let parts = reader.list("the parts", |reader| {
            Ok(read_scope(reader)?.map_or(Part::All, Part::Of))
        })?;
        Ok((root, parts.into_iter().collect()))
    })?;
    let writes = reader.list("what may be written", |reader| {
        let root = root(reader)?;
        let told = reader.list("the grants", |reader| {
            let grant = EntryId::parse(reader.text("the grant")?)?;
            Ok(read_scope(reader)?.map(|scope| (grant, scope)))
        })?;
        Ok((root, told.into_iter().flatten().collect()))
    })?;
    let gone = reader.list("the roots that are gone", |reader| {
        Ok((root(reader)?, reader.u64("the last entry taken")?))
    })?;
    let heads = reader.list("the roots to answer for", root)?;
    reader.finish()?;
    Ok(Word {
        offer: offer.into_iter().collect(),
        writes: writes.into_iter().collect(),
        gone: gone.into_iter().collect(),
        heads: heads.into_iter().collect(),
    })
}

/// The bytes of an answer: the number of the last entry that the node wrote
/// under each root that the word asked for, and 0 for none.
fn encode_heads(heads: &BTreeMap<Root, u64>) -> Vec<u8> {
    let mut writer = Writer::new(HEADS);
    let heads: Vec<_> = heads.iter().collect();
    writer.list(&heads, |writer, (root, number)| {
        writer.text(&root.to_string()).u64(**number);
    });
    writer.finish()
}

/// Reads the answer to a word.
///
/// # Errors
///
/// Refuses bytes in any other form.
pub fn decode_heads(bytes: &[u8]) -> Result<BTreeMap<Root, u64>, Malformed> {
    let mut reader = Reader::new(bytes, HEADS)?;
    let heads = reader.list("the roots", |reader| {
        let root = Root::parse(reader.text("the root")?)?;
        Ok((root, reader.u64("the last entry")?))
    })?;
    reader.finish()?;
    Ok(heads.into_iter().collect())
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
    by: BTreeMap<PublicKey, Word>,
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
    /// Whether peers say something else than before of what this node may
    /// write, or of the roots that are gone.
    pub is_told: bool,
}

impl Followed {
    /// Whether nothing is to be shown otherwise than before.
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.dropped.is_empty()
    }
}

/// The grants under a root that are not counted among those that let a peer
/// write, until the statement that takes them away is written.
pub type Parted = BTreeSet<EntryId>;

/// Both directions of the word between this node and its peers.
#[derive(Default)]
pub struct Offers {
    heard: Rc<RefCell<Heard>>,
    /// What each peer was told last, while it is connected.
    told: BTreeMap<PublicKey, Word>,
    /// The roots that their owners let this node read no more, as peers said,
    /// each with the last entry of this node's chain there that was taken.
    gone: BTreeMap<Root, u64>,
    /// What peers let this node write, as it was when their word was last
    /// followed.
    writes: BTreeMap<Root, Vec<Told>>,
    /// What each peer is asked about.
    about: BTreeMap<PublicKey, BTreeSet<Root>>,
    /// Whether what peers may read can have changed since they were told.
    is_due: bool,
    /// What each peer is told less than it may still write, see [`Parted`].
    parting: BTreeMap<PublicKey, BTreeMap<Root, Parted>>,
}

impl Offers {
    /// Has the hub hear the word of peers. It is called once for each hub,
    /// before a peer connects.
    pub fn listen<J: Journal, S: Signer>(&mut self, hub: &mut Hub<J, S>) {
        let heard = Rc::clone(&self.heard);
        hub.on(
            KIND,
            Limit::NONE,
            Box::new(move |node, peer, body| {
                // What does not read is no word. The peer is not cut for it.
                let Ok(word) = decode(body) else {
                    return Ok(Vec::new());
                };
                // The word counts from here on, so nothing that this node
                // writes later under these roots is beyond what it answers.
                let key = node.key();
                let mut heads = BTreeMap::new();
                for root in &word.heads {
                    heads.insert(*root, last_of(node, &ChainId::of(&key, root))?);
                }
                let mut heard = heard.borrow_mut();
                heard.by.insert(*peer, word);
                heard.fresh.insert(*peer);
                Ok(encode_heads(&heads))
            }),
        );
        // A new hub has no connection, so every peer is told again.
        self.told.clear();
        self.is_due = true;
    }

    /// The roots that their owners let this node read no more, as peers of
    /// the settings said since this process began. With each is the number of
    /// the last entry of this node's chain there that the owner's node took.
    #[must_use]
    pub const fn gone(&self) -> &BTreeMap<Root, u64> {
        &self.gone
    }

    /// What the peers of the settings let this node write under each root
    /// that one of them offers, with the grants that they name, as it was
    /// when their word was last followed.
    #[must_use]
    pub const fn writes(&self) -> &BTreeMap<Root, Vec<Told>> {
        &self.writes
    }

    /// The grants by which the last word of the peers lets this node write
    /// `subject` of `ty` under `root`. `None` while no peer of the settings
    /// offers the root: the statements alone say it then.
    ///
    /// This reads the word as it was heard, and not as it was last followed,
    /// so nothing is written by a grant after the answer to the word that
    /// left the grant out.
    pub fn writes_by<J: Journal, S: Signer>(
        &self,
        hub: &Hub<J, S>,
        root: &Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Option<BTreeSet<EntryId>> {
        let heard = self.heard.borrow();
        let words = heard.by.iter().filter(|(peer, _)| hub.is_named(peer));
        let mut offering = words
            .filter(|(_, word)| word.offer.contains_key(root))
            .peekable();
        offering.peek()?;
        let told = offering.flat_map(|(_, word)| word.writes.get(root).into_iter().flatten());
        let covering = told.filter(|(_, scope)| scope.covers(ty, subject));
        Some(covering.map(|(grant, _)| *grant).collect())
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

    /// What a peer is told that it may read and write now, and what no more.
    fn word_for<J: Journal, S: Signer>(
        &self,
        hub: &Hub<J, S>,
        peer: &PublicKey,
    ) -> Result<Word, JournalError> {
        let parting = self.parting.get(peer);
        let holder = NodeId::of_first_key(peer);
        let node = hub.node();
        let mut word = Word::default();
        for root in node.roots()?.into_iter().filter(is_thing) {
            let parted = parting.and_then(|parting| parting.get(&root));
            if parted.is_some() {
                word.heads.insert(root);
            }
            let parts: BTreeSet<_> = node.readable(&root, peer)?.into_iter().collect();
            if parts.iter().any(is_sent) {
                word.offer.insert(root, parts);
                let grants = node.write_grants_of(&root, &holder)?.into_iter();
                let told: Vec<Told> = grants
                    .filter(|(id, _)| !parted.is_some_and(|parted| parted.contains(id)))
                    .filter(|(_, scope)| is_told(scope))
                    .collect();
                if !told.is_empty() {
                    word.writes.insert(root, told);
                }
            } else if parts.is_empty() && node.is_withdrawn(&root, peer)? {
                word.gone.insert(root, taken(node, &root, peer)?);
            }
        }
        Ok(word)
    }

    /// Notes that a peer is to write under `root` no more by the grants of
    /// `parted`, before the statement that takes those away is written. Every
    /// word to the peer says so from now on, until [`Self::parted`]. `false`
    /// for a peer that the settings do not name: it is told nothing.
    ///
    /// The peer reads the root on until the statement is written, so this
    /// node can copy what the peer wrote until it heard.
    pub fn part<J: Journal, S: Signer>(
        &mut self,
        hub: &Hub<J, S>,
        peer: &PublicKey,
        root: Root,
        parted: &Parted,
    ) -> bool {
        if !hub.is_named(peer) {
            return false;
        }
        let parting = self.parting.entry(*peer).or_default();
        parting
            .entry(root)
            .or_default()
            .extend(parted.iter().copied());
        true
    }

    /// Asks a peer to take its word now. Gives the number of the ask, whose
    /// answer names the last entry that the peer wrote under each root that
    /// [`Self::part`] noted, and `None` when the peer is not connected or
    /// takes no ask now.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn ask<J: Journal, S: Signer>(
        &mut self,
        hub: &mut Hub<J, S>,
        peer: &PublicKey,
    ) -> Result<Option<u64>, JournalError> {
        let word = self.word_for(hub, peer)?;
        let ask = hub.ask(peer, KIND, encode(&word));
        if ask.is_some() {
            self.told.insert(*peer, word);
        }
        Ok(ask)
    }

    /// Notes that the statement that takes the grants of `parted` away was
    /// written, or will not be. From now on what the node holds says whether
    /// they let the peer write.
    pub fn parted(&mut self, peer: &PublicKey, root: &Root, parted: &Parted) {
        if let Some(parting) = self.parting.get_mut(peer) {
            if let Some(grants) = parting.get_mut(root) {
                grants.retain(|grant| !parted.contains(grant));
                if grants.is_empty() {
                    parting.remove(root);
                }
            }
            if parting.is_empty() {
                self.parting.remove(peer);
            }
        }
        self.is_due = true;
    }

    /// Tells each connected peer of the settings what it may read and write,
    /// when that is other than what it was told.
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
            let word = self.word_for(hub, &peer)?;
            if self.told.get(&peer) == Some(&word) {
                continue;
            }
            if hub.tell(&peer, KIND, encode(&word)) {
                self.told.insert(peer, word);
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
        let mut writes: BTreeMap<Root, Vec<Told>> = BTreeMap::new();
        for word in said.values() {
            for (root, parts) in &word.offer {
                if is_thing(root) && !founded(hub.node(), root)? {
                    offered
                        .entry(*root)
                        .or_default()
                        .extend(parts.iter().cloned());
                    let told = word.writes.get(root).into_iter().flatten().cloned();
                    writes.entry(*root).or_default().extend(told);
                }
            }
        }
        // A root that one peer offers is not gone, whatever another says, and
        // only a node of the owner is heard on it.
        let mut gone = BTreeMap::new();
        for (peer, word) in &said {
            for (root, taken) in &word.gone {
                if is_thing(root)
                    && !offered.contains_key(root)
                    && !founded(hub.node(), root)?
                    && hub.node().readable(root, peer)?.contains(&Part::All)
                {
                    let most = gone.entry(*root).or_insert(*taken);
                    *most = (*most).max(*taken);
                }
            }
        }
        followed.is_told = self.gone != gone || self.writes != writes;
        self.gone = gone;
        self.writes = writes;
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
        for (peer, word) in said {
            let roots: BTreeSet<Root> = word.offer.keys().copied().filter(is_thing).collect();
            if self.about.get(peer) != Some(&roots) {
                hub.name(*peer, About::Roots(roots.clone()));
                self.about.insert(*peer, roots);
            }
        }
        Ok(followed)
    }
}

/// The number of the last entry of a chain that this node holds, and 0 when
/// it holds none.
pub fn last_of<J: Journal, S: Signer>(
    node: &Node<J, S>,
    chain: &ChainId,
) -> Result<u64, JournalError> {
    Ok(match node.head(chain)? {
        HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } => head.number.get(),
        HeadReading::Unknown | HeadReading::Forked(_) => 0,
    })
}

/// The number of the last entry of the peer's chain under the root that this
/// node accepted. 0 when it accepted none.
fn taken<J: Journal, S: Signer>(
    node: &Node<J, S>,
    root: &Root,
    peer: &PublicKey,
) -> Result<u64, JournalError> {
    let chain = ChainId::of(peer, root);
    let mut next = node.journal().top(&chain)?;
    while let Some(number) = next {
        for record in node.journal().at(&chain, number)? {
            let standing = node.standing_of(&record.header().id())?;
            if standing.is_some_and(|standing| standing.verdict == Verdict::Accepted) {
                return Ok(number.get());
            }
        }
        next = number.get().checked_sub(1).and_then(Sequence::new);
    }
    Ok(0)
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
    use std::collections::{BTreeMap, BTreeSet};

    use myko_entry::{EntryId, Malformed, NodeId, Part, PublicKey, Root, Scope, TypeName};

    use super::{Offer, Word, covers, decode, decode_heads, encode, encode_heads};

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
        let mut word = Word {
            offer,
            ..Word::default()
        };
        assert_eq!(decode(&encode(&word))?, word);
        assert!(covers(word.offer.values().flatten(), &ty));
        assert!(decode(b"no offer").is_err());

        // What may be written, what is gone and what is asked go with it.
        let other = NodeId::of_first_key(&PublicKey::Ed25519([8; 32])).to_string();
        let other = Root::parse(&other.replacen("node", "thing", 1))?;
        let grant = EntryId::parse(&hash.replacen("node", "entry", 1))?;
        word.writes
            .insert(root, vec![(grant, Scope::Root), (grant, Scope::Type(ty))]);
        word.gone.insert(other, 7);
        word.heads.insert(other);
        assert_eq!(decode(&encode(&word))?, word);
        let heads = BTreeMap::from([(root, 3), (other, 0)]);
        assert_eq!(decode_heads(&encode_heads(&heads))?, heads);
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
