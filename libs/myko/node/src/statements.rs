//! Statements: who may state what, and whether a statement allowed a write
//! at its point in its chain.
//!
//! A write stands by what the journal holds, never by the order it arrived
//! in. A removal cuts at the entry it names. An expiry is judged by a
//! trusted receipt. The node's clock decides only while no receipt covers
//! the write, and that answer is provisional.

use myko_entry::{
    Access, ActsBy, ChainHead, ChainId, Change, Content, Delivery, EntryId, Holder, ListVersion,
    NodeId, NodeList, Opened, Place, PrincipalId, PublicKey, Removed, Root, Sequence, SignedHeader,
    Signer, Statement, WallTime,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

use crate::{
    checks::{Owner, Weighed, agreed, designated, designated_as},
    node::Node,
    verdict::{Awaiting, Lapse, Missing, Refusal, Verdict},
};

/// Whether a statement allowed an entry at its point in its chain.
enum Force {
    /// It did, and no clock decides it.
    Final,
    /// It does by this node's clock until this moment, and no trusted
    /// receipt covers the entry yet.
    Provisional(WallTime),
    Lapsed(Lapse),
    /// This node does not hold enough to tell.
    Unknown(Awaiting),
}

impl Force {
    /// The force of an entry that needs both statements.
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Lapsed(lapse), _) | (_, Self::Lapsed(lapse)) => Self::Lapsed(lapse),
            (Self::Unknown(awaiting), _) | (_, Self::Unknown(awaiting)) => Self::Unknown(awaiting),
            (Self::Provisional(one), Self::Provisional(other)) => Self::Provisional(one.min(other)),
            (Self::Provisional(until), Self::Final) | (Self::Final, Self::Provisional(until)) => {
                Self::Provisional(until)
            }
            (Self::Final, Self::Final) => Self::Final,
        }
    }

    /// The force of an entry that needs either statement.
    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Final, _) | (_, Self::Final) => Self::Final,
            (Self::Provisional(one), Self::Provisional(other)) => Self::Provisional(one.max(other)),
            (Self::Provisional(until), _) | (_, Self::Provisional(until)) => {
                Self::Provisional(until)
            }
            (Self::Unknown(awaiting), _) | (_, Self::Unknown(awaiting)) => Self::Unknown(awaiting),
            (Self::Lapsed(lapse), Self::Lapsed(_)) => Self::Lapsed(lapse),
        }
    }

    fn weighed(self) -> Weighed {
        match self {
            Self::Final => Verdict::Accepted.into(),
            Self::Provisional(until) => Weighed {
                verdict: Verdict::Accepted,
                until: Some(until),
            },
            Self::Lapsed(lapse) => Verdict::NotInForce(lapse).into(),
            Self::Unknown(awaiting) => Verdict::Pending(awaiting).into(),
        }
    }
}

/// Where an entry lies against the head a removal names for its chain.
enum Reach {
    /// It is that head, or an entry the head links back to.
    On,
    Off,
    /// The walk back from the head stopped at an entry this node does not
    /// hold.
    Unknown(Sequence),
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Whether the signer of a statement may state it under `root`.
    pub(crate) fn judge_statement(
        &self,
        statement: &Statement,
        key: &PublicKey,
        root: &Root,
        owner: &Owner,
    ) -> Result<Verdict, JournalError> {
        let signed_by = |nodes: &NodeList| {
            if designated(nodes, key) {
                Verdict::Accepted
            } else {
                Verdict::Refused(Refusal::NotTheirStatement)
            }
        };
        Ok(match statement {
            // NOTE(ts): a node id is the hash of the node's first key, so a
            // first key proves its own statement. A later key needs the
            // handover that key replacement builds.
            Statement::NodeKey(stated) => {
                if stated.key == *key && NodeId::of_first_key(key) == stated.node {
                    Verdict::Accepted
                } else {
                    Verdict::Unjudged(Missing::KeyReplacement)
                }
            }
            Statement::ActsFor(acts) if acts.principal != owner.id => {
                Verdict::Refused(Refusal::Misplaced)
            }
            Statement::ActsFor(_) | Statement::Grant(_) => signed_by(&owner.nodes),
            Statement::Lending(lending) if lending.borrower != owner.id => {
                Verdict::Refused(Refusal::Misplaced)
            }
            Statement::Lending(lending) => match self.principal(&lending.lender)? {
                None => Verdict::Pending(Awaiting::Founding(Root::Principal(lending.lender))),
                Some(lender) if lender.nodes.member(&lending.node).is_none() => {
                    match signed_by(&lender.nodes) {
                        Verdict::Accepted => Verdict::Refused(Refusal::NotTheirNode),
                        refused => refused,
                    }
                }
                Some(lender) => signed_by(&lender.nodes),
            },
            // NOTE(ts): the signer is checked before the lending is read, so
            // a node that is not the borrower's learns nothing by asking.
            Statement::LendingAccepted(_) if !designated(&owner.nodes, key) => {
                Verdict::Refused(Refusal::NotTheirStatement)
            }
            Statement::LendingAccepted(accepted) => {
                match self.statement(&accepted.lending, root)? {
                    Ok(Statement::Lending(_)) => Verdict::Accepted,
                    Ok(_) => Verdict::Refused(Refusal::NotAStatement),
                    Err(verdict) => verdict,
                }
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.statement(&removed, root)? {
                    Err(verdict) => verdict,
                    // NOTE(ts): retiring a key says more than withdrawing a
                    // statement, and key replacement decides what.
                    Ok(Statement::NodeKey(_)) => Verdict::Unjudged(Missing::KeyReplacement),
                    // NOTE(ts): a removal is never withdrawn. A write it cut
                    // would stand again, and standing would depend on which
                    // of the two a node held.
                    Ok(Statement::Removal(_)) => Verdict::Refused(Refusal::NotAStatement),
                    Ok(removed) => match self.speaker(&removed, owner)? {
                        Ok(nodes) => signed_by(&nodes),
                        Err(awaiting) => Verdict::Pending(awaiting),
                    },
                }
            }
        })
    }

    /// Whether the writer of a change may make it under `root`.
    pub(crate) fn judge_change(
        &self,
        change: &Change,
        key: &PublicKey,
        root: &Root,
        owner: &Owner,
        header: &SignedHeader,
    ) -> Result<Weighed, JournalError> {
        let force = match &change.by {
            ActsBy::Designation(list) if *list != ListVersion::FIRST => {
                return Ok(Verdict::Unjudged(Missing::ListChange).into());
            }
            ActsBy::Designation(_) if change.made_for == owner.id => {
                if designated_as(&owner.nodes, &change.writer, key) {
                    Force::Final
                } else {
                    return Ok(Verdict::Refused(Refusal::NotDesignated).into());
                }
            }
            ActsBy::Designation(_) => match self.granted(change, key, root, owner, header)? {
                Ok(force) => force,
                Err(verdict) => return Ok(verdict.into()),
            },
            ActsBy::Statement(named) => {
                match self.stated(change, named, key, root, owner, header)? {
                    Ok(force) => force,
                    Err(verdict) => return Ok(verdict.into()),
                }
            }
        };
        Ok(match agreed(change, owner, root) {
            Verdict::Accepted => force.weighed(),
            verdict => verdict.into(),
        })
    }

    /// The force of a change that a designated node of another principal
    /// makes for that principal, through a grant the principal holds.
    fn granted(
        &self,
        change: &Change,
        key: &PublicKey,
        root: &Root,
        owner: &Owner,
        header: &SignedHeader,
    ) -> Result<Result<Force, Verdict>, JournalError> {
        let Some(theirs) = self.principal(&change.made_for)? else {
            let founding = Root::Principal(change.made_for);
            return Ok(Err(Verdict::Pending(Awaiting::Founding(founding))));
        };
        if !designated_as(&theirs.nodes, &change.writer, key) {
            return Ok(Err(Verdict::Refused(Refusal::NotDesignated)));
        }
        let mut force = None;
        for (id, content) in self.said(&owner.nodes, root)? {
            let Content::Statement(Statement::Grant(grant)) = content else {
                continue;
            };
            if grant.holder == Holder::Principal(change.made_for)
                && grant.allows(Access::Write, &change.ty, &change.subject)
            {
                let one = self.force(&id, grant.not_after, &owner.nodes, owner, root, header)?;
                force = Some(match force {
                    Some(other) => one.or(other),
                    None => one,
                });
            }
        }
        // NOTE(ts): a grant sits in its signer's chain and the write in the
        // writer's, so nothing orders their arrival. The write waits.
        Ok(force.ok_or(Verdict::Pending(Awaiting::Grant(change.made_for))))
    }

    /// The force of a change that names a statement.
    fn stated(
        &self,
        change: &Change,
        named: &EntryId,
        key: &PublicKey,
        root: &Root,
        owner: &Owner,
        header: &SignedHeader,
    ) -> Result<Result<Force, Verdict>, JournalError> {
        // NOTE(ts): the first check asks for a statement that this key signs
        // for the writer. A node id is the hash of the node's first key, so
        // the key answers for itself until a key is replaced.
        if NodeId::of_first_key(key) != change.writer
            && !designated_as(&owner.nodes, &change.writer, key)
        {
            return Ok(Err(Verdict::Unjudged(Missing::KeyReplacement)));
        }
        let statement = match self.statement(named, root)? {
            Ok(statement) => statement,
            Err(verdict) => return Ok(Err(verdict)),
        };
        let actor = |node: NodeId, principal: PrincipalId| {
            if node == change.writer && principal == change.made_for {
                Ok(())
            } else {
                Err(Verdict::Refused(Refusal::NotTheStatedActor))
            }
        };
        Ok(match statement {
            Statement::ActsFor(acts) => match actor(acts.node, acts.principal) {
                Ok(()) => {
                    Ok(self.force(named, acts.not_after, &owner.nodes, owner, root, header)?)
                }
                Err(verdict) => Err(verdict),
            },
            Statement::Grant(grant) => {
                let Holder::Node(holder) = grant.holder else {
                    // A principal's grant is used by its designated nodes,
                    // which name their designation.
                    return Ok(Err(Verdict::Refused(Refusal::NotAStatement)));
                };
                if let Err(verdict) = actor(holder, owner.id) {
                    Err(verdict)
                } else if grant.allows(Access::Write, &change.ty, &change.subject) {
                    Ok(self.force(named, grant.not_after, &owner.nodes, owner, root, header)?)
                } else {
                    Err(Verdict::Refused(Refusal::OutsideGrant))
                }
            }
            Statement::Lending(lending) => {
                if let Err(verdict) = actor(lending.node, lending.borrower) {
                    return Ok(Err(verdict));
                }
                let Some(lender) = self.principal(&lending.lender)? else {
                    let founding = Root::Principal(lending.lender);
                    return Ok(Err(Verdict::Pending(Awaiting::Founding(founding))));
                };
                // NOTE(ts): the lender's half alone lets the node act for
                // nobody. The borrower's half is searched for in the chains
                // of the borrower's own nodes, where no other key can write.
                let mut accepted = None;
                for (id, content) in self.said(&owner.nodes, root)? {
                    if matches!(
                        content,
                        Content::Statement(Statement::LendingAccepted(half)) if half.lending == *named
                    ) {
                        let one = self.force(&id, None, &owner.nodes, owner, root, header)?;
                        accepted = Some(match accepted {
                            Some(other) => one.or(other),
                            None => one,
                        });
                    }
                }
                match accepted {
                    None => Err(Verdict::Refused(Refusal::NoAcceptance)),
                    Some(accepted) => Ok(self
                        .force(named, lending.not_after, &lender.nodes, owner, root, header)?
                        .and(accepted)),
                }
            }
            Statement::NodeKey(_) | Statement::LendingAccepted(_) | Statement::Removal(_) => {
                Err(Verdict::Refused(Refusal::NotAStatement))
            }
        })
    }

    /// Whether `statement` allowed the entry of `header`. `speaker` is the
    /// node list of the principal the statement speaks for, whose nodes
    /// alone remove it.
    fn force(
        &self,
        statement: &EntryId,
        not_after: Option<WallTime>,
        speaker: &NodeList,
        owner: &Owner,
        root: &Root,
        header: &SignedHeader,
    ) -> Result<Force, JournalError> {
        let chain = header.chain();
        let mut unknown = None;
        for (removal_id, content) in self.said(speaker, root)? {
            let Content::Statement(Statement::Removal(removal)) = content else {
                continue;
            };
            if removal.removes != Removed::Statement(*statement) {
                continue;
            }
            // NOTE(ts): the removal alone decides. Past the entry it names
            // for this chain nothing stands, whatever a receipt covers and
            // whichever of the two arrived first.
            let reach = match removal.last_in(&chain) {
                Some(head) => self.reach(head, header)?,
                None => Reach::Off,
            };
            match reach {
                Reach::On => {}
                Reach::Off => {
                    return Ok(Force::Lapsed(Lapse::Removed {
                        statement: *statement,
                        removal: removal_id,
                    }));
                }
                Reach::Unknown(number) => unknown = Some(Awaiting::Successor { chain, number }),
            }
        }
        if let Some(awaiting) = unknown {
            return Ok(Force::Unknown(awaiting));
        }
        let Some(end) = not_after else {
            return Ok(Force::Final);
        };
        // NOTE(ts): a receipt is trusted when a receipt signer on the list
        // of the root's owner signed it, which the check of the receipt
        // itself established. The writer's own date is never read.
        let mut covered_late = false;
        for (_, content) in self.said(&owner.nodes, root)? {
            let Content::Receipt(receipt) = content else {
                continue;
            };
            let Some(head) = receipt.heads().iter().find(|head| head.chain == chain) else {
                continue;
            };
            if self.reaches(head, header)? {
                if receipt.time <= end {
                    return Ok(Force::Final);
                }
                covered_late = true;
            }
        }
        Ok(if !covered_late && self.env.clock.now() <= end {
            Force::Provisional(end)
        } else {
            Force::Lapsed(Lapse::Expired {
                statement: *statement,
            })
        })
    }

    /// The statement `id`, when this node holds it as accepted under `root`.
    /// Otherwise the verdict of an entry that rests on it.
    fn statement(
        &self,
        id: &EntryId,
        root: &Root,
    ) -> Result<Result<Statement, Verdict>, JournalError> {
        let waiting = Err(Verdict::Pending(Awaiting::Statement(*id)));
        let Some(record) = self.journal.entry(id)? else {
            return Ok(waiting);
        };
        let opening = match record.header().opening() {
            Some(opening) => Some(opening),
            None => self.opening(&record.header().chain())?,
        };
        match opening {
            None => return Ok(waiting),
            Some((_, under)) if under != *root => {
                return Ok(Err(Verdict::Refused(Refusal::NotAStatement)));
            }
            Some(_) => {}
        }
        let (Shelf::Accepted, Delivery::Full(entry)) = (record.shelf, record.delivery()) else {
            return Ok(waiting);
        };
        Ok(match entry.open() {
            Ok(Opened::Content(Content::Statement(statement))) => Ok(statement),
            Ok(Opened::Content(_)) => Err(Verdict::Refused(Refusal::NotAStatement)),
            Ok(Opened::UnknownKind(_)) | Err(_) => waiting,
        })
    }

    /// The node list of the principal a statement speaks for. A lending
    /// speaks for its lender, and every other statement for the owner of
    /// the root it sits under.
    fn speaker(
        &self,
        statement: &Statement,
        owner: &Owner,
    ) -> Result<Result<NodeList, Awaiting>, JournalError> {
        Ok(match statement {
            Statement::Lending(lending) => self
                .principal(&lending.lender)?
                .map(|lender| lender.nodes)
                .ok_or(Awaiting::Founding(Root::Principal(lending.lender))),
            _ => Ok(owner.nodes.clone()),
        })
    }

    /// Everything accepted, with its content, in the chains of `nodes` under
    /// `root`, oldest first in each chain. It includes the entry this node
    /// is about to accept. The walk ends at the last entry that left
    /// quarantine, never at a number an entry only claims.
    fn said(&self, nodes: &NodeList, root: &Root) -> Result<Vec<(EntryId, Content)>, JournalError> {
        let mut said = Vec::new();
        for member in nodes.members() {
            let chain = ChainId::of(&member.key, root);
            let Some(top) = self.reached.get(&chain).copied() else {
                continue;
            };
            let mut at = Some(Sequence::FIRST);
            while let Some(number) = at.filter(|number| *number <= top) {
                for record in self.journal.at(&chain, number)? {
                    if record.shelf == Shelf::Accepted {
                        said.extend(opened(&record));
                    }
                }
                at = number.next();
            }
        }
        if let Some(arriving) = &self.arriving {
            let chain = arriving.header().chain();
            let theirs = nodes
                .members()
                .iter()
                .any(|member| ChainId::of(&member.key, root) == chain);
            if theirs && said.iter().all(|(id, _)| *id != arriving.header().id()) {
                said.extend(opened(arriving));
            }
        }
        Ok(said)
    }

    /// Where `target` lies against `head`, a head of its own chain.
    fn reach(&self, head: &ChainHead, target: &SignedHeader) -> Result<Reach, JournalError> {
        let Some(number) = target.number() else {
            return Ok(Reach::Off);
        };
        let mut entry = head.entry;
        let mut at = head.number;
        while at > number {
            let Some(record) = self.journal.entry(&entry)? else {
                return Ok(Reach::Unknown(at));
            };
            if record.header().chain() != head.chain || record.number() != at {
                return Ok(Reach::Off);
            }
            let (Place::Next(link), Some(before)) =
                (&record.header().fields().place, at.previous())
            else {
                return Ok(Reach::Off);
            };
            entry = link.previous();
            at = before;
        }
        Ok(if at == number && entry == target.id() {
            Reach::On
        } else {
            Reach::Off
        })
    }

    /// The accepted entries that a removal or a receipt may move, when
    /// `record` is one and is about to be accepted.
    pub(crate) fn touched_by(&self, record: &Record) -> Result<Vec<Record>, JournalError> {
        let Some((_, content)) = opened(record) else {
            return Ok(Vec::new());
        };
        match content {
            // NOTE(ts): a receipt makes a provisional entry final, or shows
            // that the chain reached it only after the expiry.
            Content::Receipt(_) => {
                let mut touched = Vec::new();
                for id in self.provisional.keys() {
                    touched.extend(self.journal.entry(id)?);
                }
                Ok(touched)
            }
            Content::Statement(Statement::Removal(removal)) => {
                let opening = match record.header().opening() {
                    Some(opening) => Some(opening),
                    None => self.opening(&record.header().chain())?,
                };
                let Some((_, root)) = opening else {
                    return Ok(Vec::new());
                };
                let mut touched = Vec::new();
                let forks = self.journal.forks()?;
                // NOTE(ts): only a chain with an entry off quarantine holds
                // anything to move, and the walk starts at the last such
                // entry. A quarantined entry can claim any number.
                for (chain, top) in &self.reached {
                    if !matches!(self.opening(chain)?, Some((_, under)) if under == root) {
                        continue;
                    }
                    // NOTE(ts): the walk goes down to the named entry. Where
                    // the chain forks at or before it, an entry at a lower
                    // number can lie on another branch, so the walk goes
                    // down to the fork.
                    let forked = forks
                        .iter()
                        .filter(|(forked, _)| forked == chain)
                        .map(|(_, number)| *number)
                        .min();
                    let floor = match (removal.last_in(chain), forked) {
                        (None, _) => None,
                        (Some(last), Some(fork)) if fork <= last.number => fork.previous(),
                        (Some(last), _) => Some(last.number),
                    };
                    let mut at = Some(*top);
                    while let Some(number) =
                        at.filter(|number| floor.is_none_or(|floor| *number > floor))
                    {
                        touched.extend(
                            self.journal
                                .at(chain, number)?
                                .into_iter()
                                .filter(|held| held.shelf == Shelf::Accepted),
                        );
                        at = number.previous();
                    }
                }
                Ok(touched)
            }
            _ => Ok(Vec::new()),
        }
    }
}

/// The content of a record held in full.
fn opened(record: &Record) -> Option<(EntryId, Content)> {
    let Delivery::Full(entry) = record.delivery() else {
        return None;
    };
    match entry.open() {
        Ok(Opened::Content(content)) => Some((record.header().id(), content)),
        _ => None,
    }
}
