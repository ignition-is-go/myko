//! The checks an entry passes before the node holds it, and the reads of the
//! journal they rest on.

use myko_entry::{
    Authority, ChainHead, ChainId, Change, Content, Delivery, Durable, FoundPrincipal, ListVersion,
    Member, NodeId, NodeList, Opened, Place, PrincipalId, PublicKey, Root, RuleSet, Sequence,
    SignedHeader, Signer, WallTime, is_majority,
};
use myko_journal::{Journal, JournalError, Shelf};

use crate::{
    node::Node,
    verdict::{Awaiting, Fork, Missing, Refusal, Verdict},
};

/// The owner of a root and the nodes it designated.
pub struct Owner {
    pub id: PrincipalId,
    pub nodes: NodeList,
}

/// A verdict. For an entry that is accepted before any trusted receipt
/// covers it, `until` is the last moment its statement is valid.
pub struct Weighed {
    pub verdict: Verdict,
    pub until: Option<WallTime>,
}

impl From<Verdict> for Weighed {
    fn from(verdict: Verdict) -> Self {
        Self {
            verdict,
            until: None,
        }
    }
}

/// Whether `key` is the key of `node` on `nodes`.
pub fn designated_as(nodes: &NodeList, node: &NodeId, key: &PublicKey) -> bool {
    nodes.member(node).is_some_and(|member| member.key == *key)
}

/// Whether `key` is the key of any node on `nodes`, whatever its role.
pub fn designated(nodes: &NodeList, key: &PublicKey) -> bool {
    nodes.members().iter().any(|member| member.key == *key)
}

/// The proof a change carries that it was agreed, where it needs one.
pub fn agreed(change: &Change, owner: &Owner, root: &Root) -> Verdict {
    match &change.authority {
        Authority::Relaxed => Verdict::Accepted,
        Authority::Strict(decision) if decision.list != ListVersion::FIRST => {
            Verdict::Unjudged(Missing::ListChange)
        }
        Authority::Strict(decision) => {
            let ballot = change.ballot(owner.id, *root, decision.record, decision.list);
            match owner.nodes.verify_majority(&ballot, decision.votes()) {
                Ok(()) => Verdict::Accepted,
                Err(refused) => Verdict::Refused(Refusal::NoMajority(refused)),
            }
        }
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// The four entry checks, as far as this build applies them.
    pub(crate) fn weigh(&self, durable: &Durable) -> Result<Weighed, JournalError> {
        let header = durable.header();
        if header.fields().rules != RuleSet::CURRENT {
            return Ok(Verdict::Pending(Awaiting::Rules(header.fields().rules)).into());
        }
        let number = durable.number();
        let chain = header.chain();
        if let Place::Next(link) = &header.fields().place {
            let before = Awaiting::Predecessor {
                chain,
                number: number.previous().unwrap_or(Sequence::FIRST),
            };
            match self.journal.entry(&link.previous())? {
                None => return Ok(Verdict::Pending(before).into()),
                Some(previous) if previous.shelf == Shelf::Quarantined => {
                    return Ok(Verdict::Pending(before).into());
                }
                Some(previous)
                    if previous.header().chain() != chain
                        || previous.number().next() != Some(number) =>
                {
                    return Ok(Verdict::Refused(Refusal::BrokenLink).into());
                }
                Some(_) => {}
            }
        }
        let known = match header.opening() {
            Some(opening) => Some(opening),
            None => self.opening(&chain)?,
        };
        let Some((key, root)) = known else {
            return Ok(Verdict::Pending(Awaiting::Predecessor {
                chain,
                number: Sequence::FIRST,
            })
            .into());
        };
        let shares_number = self
            .journal
            .at(&chain, number)?
            .iter()
            .any(|record| record.header().id() != header.id());
        if (shares_number || self.frozen.contains(&key)) && !self.covered(header, &root)? {
            return Ok(if shares_number {
                Verdict::Forked(Fork { key, chain, number })
            } else {
                Verdict::Held
            }
            .into());
        }
        let Delivery::Full(entry) = durable.delivery() else {
            return Ok(Verdict::Withheld.into());
        };
        let content = match entry.open() {
            Ok(Opened::Content(content)) => content,
            Ok(Opened::UnknownKind(kind)) => {
                return Ok(Verdict::Pending(Awaiting::Reader(kind)).into());
            }
            Err(malformed) => return Ok(Verdict::Refused(Refusal::Malformed(malformed)).into()),
        };
        self.judge_content(&content, &key, &root, header)
    }

    pub(crate) fn judge_content(
        &self,
        content: &Content,
        key: &PublicKey,
        root: &Root,
        header: &SignedHeader,
    ) -> Result<Weighed, JournalError> {
        if let Content::FoundPrincipal(_) = content {
            return Ok(Verdict::Accepted.into());
        }
        let owner = match content {
            Content::FoundThing(founding) => self.owner(&Root::Principal(founding.owner))?,
            _ => self.owner(root)?,
        };
        let owner = match owner {
            Ok(owner) => owner,
            Err(awaiting) => return Ok(Verdict::Pending(awaiting).into()),
        };
        let signs_as = |node: &NodeId| {
            owner
                .nodes
                .member(node)
                .filter(|member| member.key == *key)
                .copied()
        };
        let verdict = match content {
            Content::FoundPrincipal(_) => Verdict::Accepted,
            // NOTE(ts): a founding names no statement, so only a designated
            // node founds a thing for its owner.
            Content::FoundThing(_) => {
                if designated(&owner.nodes, key) {
                    Verdict::Accepted
                } else {
                    Verdict::Refused(Refusal::NotDesignated)
                }
            }
            Content::ChangeNodes(_) => Verdict::Unjudged(Missing::ListChange),
            Content::Receipt(receipt) => {
                if receipt.list != ListVersion::FIRST {
                    Verdict::Unjudged(Missing::ListChange)
                } else if receipt.owner == owner.id
                    && signs_as(&receipt.signer).is_some_and(|member| member.roles.signs_receipts())
                {
                    Verdict::Accepted
                } else {
                    Verdict::Refused(Refusal::NotAReceiptSigner)
                }
            }
            Content::Change(change) => {
                return self.judge_change(change, key, root, &owner, header);
            }
            Content::Statement(statement) => self.judge_statement(statement, key, root, &owner)?,
        };
        Ok(verdict.into())
    }

    /// The key and root of a chain, from its first entry.
    pub(crate) fn opening(
        &self,
        chain: &ChainId,
    ) -> Result<Option<(PublicKey, Root)>, JournalError> {
        Ok(self
            .journal
            .at(chain, Sequence::FIRST)?
            .iter()
            .find_map(|record| record.header().opening()))
    }

    pub(crate) fn founding(&self, root: &Root) -> Result<Option<Content>, JournalError> {
        let Some(id) = self.roots.get(root) else {
            return Ok(None);
        };
        Ok(self.journal.entry(id)?.and_then(|record| {
            let Delivery::Full(entry) = record.delivery() else {
                return None;
            };
            match entry.open() {
                Ok(Opened::Content(content)) => Some(content),
                _ => None,
            }
        }))
    }

    pub(crate) fn principal(
        &self,
        id: &PrincipalId,
    ) -> Result<Option<FoundPrincipal>, JournalError> {
        Ok(match self.founding(&Root::Principal(*id))? {
            Some(Content::FoundPrincipal(founding)) => Some(founding),
            _ => None,
        })
    }

    /// The owner of `root`, or the founding this node must hold first.
    pub(crate) fn owner(&self, root: &Root) -> Result<Result<Owner, Awaiting>, JournalError> {
        let id = match root {
            Root::Principal(id) => *id,
            Root::Thing(_) => match self.founding(root)? {
                Some(Content::FoundThing(founding)) => founding.owner,
                _ => return Ok(Err(Awaiting::Founding(*root))),
            },
        };
        Ok(self
            .principal(&id)?
            .map(|founding| Owner {
                id,
                nodes: founding.nodes,
            })
            .ok_or(Awaiting::Founding(Root::Principal(id))))
    }

    /// The newest entry this node may show of a chain with no fork.
    pub(crate) fn copy_head(&self, chain: &ChainId) -> Result<Option<ChainHead>, JournalError> {
        let mut at = self.reached.get(chain).copied();
        while let Some(number) = at {
            let shown = self
                .journal
                .at(chain, number)?
                .into_iter()
                .find(|record| record.shelf != Shelf::Quarantined);
            if let Some(record) = shown {
                return Ok(record.header().head());
            }
            at = number.previous();
        }
        Ok(None)
    }

    /// The latest head that a receipt in `signer_chain` names for `chain`.
    pub(crate) fn last_named(
        &self,
        signer_chain: &ChainId,
        chain: &ChainId,
    ) -> Result<Option<ChainHead>, JournalError> {
        let mut at = self.reached.get(signer_chain).copied();
        while let Some(number) = at {
            for record in self.journal.at(signer_chain, number)? {
                let (Shelf::Accepted, Delivery::Full(entry)) = (record.shelf, record.delivery())
                else {
                    continue;
                };
                if let Ok(Opened::Content(Content::Receipt(receipt))) = entry.open()
                    && let Some(head) = receipt.heads().iter().find(|head| head.chain == *chain)
                {
                    return Ok(Some(*head));
                }
            }
            at = number.previous();
        }
        Ok(None)
    }

    /// The latest head each receipt signer of the root's owner named for
    /// `chain`, with the signer, one for each signer that named any.
    pub(crate) fn receipted(
        &self,
        root: &Root,
        chain: &ChainId,
    ) -> Result<Vec<(Member, ChainHead)>, JournalError> {
        let Ok(owner) = self.owner(root)? else {
            return Ok(Vec::new());
        };
        let mut heads = Vec::new();
        for member in owner.nodes.members() {
            if member.roles.signs_receipts()
                && let Some(head) = self.last_named(&ChainId::of(&member.key, root), chain)?
            {
                heads.push((*member, head));
            }
        }
        Ok(heads)
    }

    /// Whether receipts from a majority of the owner's voters cover this
    /// entry. Two majorities share a voter, and a signer names one entry at
    /// one number, so at most one branch of a fork is covered.
    ///
    /// A receipt from a signer with no vote never counts here. If it did,
    /// adding a receipt signer would change which branch stands.
    pub(crate) fn covered(&self, header: &SignedHeader, root: &Root) -> Result<bool, JournalError> {
        let Ok(owner) = self.owner(root)? else {
            return Ok(false);
        };
        let mut covering = 0_usize;
        for (signer, head) in self.receipted(root, &header.chain())? {
            if signer.roles.votes() && self.reaches(&head, header)? {
                covering = covering.saturating_add(1);
            }
        }
        Ok(is_majority(covering, owner.nodes.voters()))
    }

    /// Whether `target` is `head` or an entry `head` links back to.
    pub(crate) fn reaches(
        &self,
        head: &ChainHead,
        target: &SignedHeader,
    ) -> Result<bool, JournalError> {
        let Some(number) = target.number() else {
            return Ok(false);
        };
        let mut entry = head.entry;
        let mut at = head.number;
        while at > number {
            let Some(record) = self.journal.entry(&entry)? else {
                return Ok(false);
            };
            let Place::Next(link) = &record.header().fields().place else {
                return Ok(false);
            };
            entry = link.previous();
            let Some(before) = at.previous() else {
                return Ok(false);
            };
            at = before;
        }
        Ok(at == number && entry == target.id())
    }
}
