//! Nodes that vote on nothing, and what voters that were taken off make them
//! hear.
//!
//! A reader takes entries from anybody, in any order. Some hear only what is
//! true, some are behind, some hear only the voters that were taken off, and
//! some hear both. What a reader may believe is worked out here from the
//! decisions alone, without the node's rules: a decision counts under the list
//! in force at its place, on the line that the reader holds.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Act, ActsBy, Authority, Change, Content, Cut, Decided, Decision, DecisionId, Entry, EntryId,
    Finished, KeyRemoval, Leaf, ListChange, Motion, NodeList, Opened, PrincipalId, RecordChange,
    RecordVersion, Roles, Root, Salt, Signs, Strict,
};
use myko_node::{Awaiting, Draft, Verdict};
use myko_proof_slice::{Disk, EVERY_ROLE, Mesh, Outcome, Who};

/// A node that signs receipts and votes on nothing.
pub const RECEIPTS: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hears {
    Truth,
    /// Only the first part of what there is.
    TheStart,
    /// Only the voters that were taken off.
    Lies,
    Both,
}

/// What an entry carries of a decision.
#[derive(Debug, Clone, Copy)]
struct Carried {
    decision: DecisionId,
    list: DecisionId,
    changes_the_list: bool,
}

pub struct Reader {
    pub who: Who,
    pub hears: Hears,
    /// For each list, the changes of it that this node could check first. More than
    /// one when one entry gave several of them their place.
    first: BTreeMap<DecisionId, BTreeSet<DecisionId>>,
}

/// Somebody who holds keys of voters and signs what they like.
pub struct Readers {
    owner: PrincipalId,
    root: Root,
    pub all: Vec<Reader>,
    /// It writes the entries that carry lies.
    carrier: Who,
    pub lies: Vec<Entry>,
    /// Who signed each lie.
    signed: BTreeMap<EntryId, Vec<Who>>,
    pub false_ones: BTreeSet<DecisionId>,
    /// The entries whose votes are for no decision.
    unproved: BTreeSet<EntryId>,
    below: BTreeMap<DecisionId, DecisionId>,
    carried: BTreeMap<EntryId, Carried>,
}

/// Everything a lie is made of.
pub struct Lie<'a> {
    pub list: DecisionId,
    pub below: DecisionId,
    pub says: Says,
    pub voters: &'a [Who],
}

pub enum Says {
    Version(Box<Motion>, RecordVersion),
    /// The list is these, under the keys that they have.
    List(Vec<Who>),
    /// The key of this node counts for nothing.
    Removal(Who),
    /// What this decision of the owner says, at the place that it has, made
    /// under the list of the voters.
    Again(Decision),
    /// Nothing new. The votes are for this decision of the owner, which is made
    /// under another list.
    Votes(Decision),
}

impl Reader {
    pub const fn new(who: Who, hears: Hears) -> Self {
        Self {
            who,
            hears,
            first: BTreeMap::new(),
        }
    }
}

impl Readers {
    pub const fn new(owner: PrincipalId, root: Root, carrier: Who, all: Vec<Reader>) -> Self {
        Self {
            owner,
            root,
            all,
            carrier,
            lies: Vec::new(),
            signed: BTreeMap::new(),
            false_ones: BTreeSet::new(),
            unproved: BTreeSet::new(),
            below: BTreeMap::new(),
            carried: BTreeMap::new(),
        }
    }

    pub fn follows(&mut self, decision: &Decision) {
        self.below.insert(decision.id(), decision.below());
    }

    /// Writes down what `entry` carries of a decision, if anything.
    pub fn reads(&mut self, entry: &Entry) -> Outcome {
        let Opened::Content(content) = entry.open()? else {
            return Ok(());
        };
        let (decision, list, changes_the_list) = match content {
            Content::Decided(decided) => (
                decided.decision(),
                decided.backing.under,
                matches!(decided.leaf.act, Act::List(_) | Act::Beside(_)),
            ),
            Content::Change(change) => {
                let Some(strict) = change.authority.decision() else {
                    return Ok(());
                };
                let motion = Motion {
                    ty: change.ty.clone(),
                    subject: change.subject.clone(),
                    edit: change.edit.clone(),
                    ready: change.authority.ready().to_vec(),
                };
                let leaf = strict.leaf(self.root, motion);
                let decision = strict.backing.decision(self.owner, &leaf);
                (decision, strict.backing.under, false)
            }
            _ => return Ok(()),
        };
        self.carried.insert(
            entry.header().id(),
            Carried {
                decision,
                list,
                changes_the_list,
            },
        );
        Ok(())
    }

    /// Has `lie.voters` sign a decision that nobody asked their nodes for, and
    /// an entry carry it.
    pub fn lie<J: Disk>(&mut self, mesh: &Mesh<J>, lie: Lie<'_>) -> Outcome<Finished> {
        let founding = DecisionId::founding(&self.owner);
        let act = match lie.says {
            Says::Again(decision) => {
                let (below, seed) = (decision.below(), decision.seed());
                let leaves = decision.leaves().to_vec();
                let again = Decision::new(self.owner, lie.list, below, seed, leaves);
                let again = again.ok_or("the changes of a decision")?;
                self.false_ones.insert(again.id());
                return self.carry(mesh, lie.list, again, lie.voters);
            }
            Says::Votes(decision) => {
                let had = self.lies.len();
                let finished = self.carry(mesh, lie.list, decision, lie.voters)?;
                let new = self.lies.iter().skip(had);
                self.unproved.extend(new.map(|entry| entry.header().id()));
                return Ok(finished);
            }
            Says::Version(motion, version) => Act::Change(Box::new(RecordChange {
                last: founding,
                version,
                motion: *motion,
            })),
            Says::List(nodes) => {
                let nodes = nodes
                    .into_iter()
                    .map(|who| mesh.member(who, EVERY_ROLE))
                    .collect::<Outcome<Vec<_>>>()?;
                let nodes = NodeList::new(nodes)?;
                Act::List(Box::new(ListChange::new(nodes, Vec::new(), Vec::new())))
            }
            Says::Removal(who) => {
                let key = mesh.node(who)?.key();
                let cut = Cut::Here(Vec::new());
                Act::Removal(Box::new(KeyRemoval::new(key, cut, Vec::new(), Vec::new())))
            }
        };
        let root = match &act {
            Act::List(_) => Root::Principal(self.owner),
            _ => self.root,
        };
        let leaf = Leaf {
            root,
            last_in_root: founding,
            act,
        };
        let salt = Salt([u8::try_from(self.lies.len() % 251)?; 32]);
        let decision =
            Decision::new(self.owner, lie.list, lie.below, salt, vec![leaf]).ok_or("one change")?;
        self.false_ones.insert(decision.id());
        self.carry(mesh, lie.list, decision, lie.voters)
    }

    /// Has `voters` sign `decision` under `list`, and an entry carry it.
    fn carry<J: Disk>(
        &mut self,
        mesh: &Mesh<J>,
        list: DecisionId,
        decision: Decision,
        voters: &[Who],
    ) -> Outcome<Finished> {
        let founding = DecisionId::founding(&self.owner);
        let first = *voters.first().ok_or("nobody signs")?;
        let proof = mesh.proof(first, &decision, list, voters)?;
        self.follows(&decision);
        let finished = Finished { decision, proof };
        for (leaf, backing) in finished.decision.shown(&finished.proof) {
            let content = match leaf.act {
                Act::Change(change) => {
                    let draft = Draft {
                        ty: change.motion.ty,
                        subject: change.motion.subject,
                        edit: change.motion.edit,
                        authority: Authority::Strict(Box::new(Strict {
                            last_in_root: leaf.last_in_root,
                            last: change.last,
                            version: change.version,
                            backing,
                        })),
                    };
                    Content::Change(Box::new(Change {
                        by: ActsBy::Designation(founding),
                        ..mesh.change(self.carrier, self.owner, draft)?
                    }))
                }
                act => Content::Decided(Box::new(Decided {
                    owner: self.owner,
                    leaf: Leaf { act, ..leaf },
                    backing,
                })),
            };
            let entry = mesh.forge_content(self.carrier, leaf.root, &content)?;
            self.reads(&entry)?;
            let id = entry.header().id();
            self.signed.insert(id, voters.to_vec());
            self.lies.push(entry);
        }
        Ok(finished)
    }

    /// The list whose voters signed what `entry` carries.
    pub fn list_of(&self, entry: &Entry) -> Option<DecisionId> {
        Some(self.carried.get(&entry.header().id())?.list)
    }

    /// Whether `who` can be handed `lie`. A node that is shown a vote of its
    /// own that it never gave stops voting, and that is another rule.
    pub fn is_for(&self, who: Who, lie: &Entry) -> bool {
        self.signed
            .get(&lie.header().id())
            .is_none_or(|by| !by.contains(&who))
    }

    /// Hands `entry` to the reader at `at`, and checks what it believes then.
    pub fn hand<J: Disk>(&mut self, mesh: &mut Mesh<J>, at: usize, entry: &Entry) -> Outcome {
        let who = self.all[at].who;
        mesh.deliver(who, entry)?;
        let mut new: BTreeMap<DecisionId, BTreeSet<DecisionId>> = BTreeMap::new();
        let node = mesh.node(who)?;
        let changes = self.carried.iter().filter(|(id, one)| {
            // Votes of another list show no change of this one.
            one.changes_the_list && !self.unproved.contains(*id)
        });
        for (id, one) in changes {
            if self.is_on_the_line(node.next_lists()?, one.list)
                && node
                    .standing_of(id)
                    .is_some_and(|standing| standing.in_chain && !lacks_the_list(&standing.verdict))
            {
                new.entry(one.list).or_default().insert(one.decision);
            }
        }
        let reader = &mut self.all[at];
        for (list, changes) in new {
            reader.first.entry(list).or_insert(changes);
        }
        self.believes(mesh, at)
    }

    fn believes<J: Disk>(&self, mesh: &Mesh<J>, at: usize) -> Outcome {
        let reader = &self.all[at];
        let next = mesh.node(reader.who)?.next_lists()?;
        for (list, held) in next {
            if !reader
                .first
                .get(list)
                .is_some_and(|first| first.contains(held))
            {
                return Err(format!("{at} follows {held}, which it did not hold first").into());
            }
        }
        for list in reader.first.keys() {
            if !next.contains_key(list) && self.is_on_the_line(next, *list) {
                return Err(format!("{at} holds a change of {list} and does not say so").into());
            }
        }
        self.judges(mesh, reader.who)
    }

    /// Whether `list` is one that a node reaches from the first list.
    fn is_on_the_line(&self, next: &BTreeMap<DecisionId, DecisionId>, list: DecisionId) -> bool {
        let first = DecisionId::founding(&self.owner);
        std::iter::successors(Some(first), |at| next.get(at).copied()).any(|one| one == list)
    }

    /// Checks that `who` believes no decision that is not finished on the line
    /// that it holds.
    pub fn judges<J: Disk>(&self, mesh: &Mesh<J>, who: Who) -> Outcome {
        let node = mesh.node(who)?;
        let next = node.next_lists()?;
        for (id, one) in &self.carried {
            let Some(standing) = node.standing_of(id) else {
                continue;
            };
            if standing.verdict != Verdict::Accepted {
                continue;
            }
            if self.unproved.contains(id) {
                return Err(format!("{who:?} believes votes of another list: {id}").into());
            }
            if !self.is_on_the_line(next, one.list) {
                return Err(format!("{who:?} believes a list that it does not hold: {id}").into());
            }
            let Some(end) = next.get(&one.list) else {
                continue;
            };
            let mut line = std::iter::successors(Some(*end), |at| self.below.get(at).copied());
            if !line.any(|decision| decision == one.decision) {
                return Err(format!("{who:?} believes {id} under a list that ended").into());
            }
        }
        Ok(())
    }

    /// Whether `who` follows a change of a list that nobody asked the nodes
    /// for. It has to say that it holds two.
    pub fn was_misled<J: Disk>(&self, mesh: &Mesh<J>, who: Who) -> Outcome<bool> {
        let node = mesh.node(who)?;
        Ok(node
            .next_lists()?
            .values()
            .any(|held| self.false_ones.contains(held)))
    }
}

/// Whether the node knows the name of the list and not yet who is on it.
const fn lacks_the_list(verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Pending(Awaiting::List(_)))
}
