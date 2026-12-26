//! What nodes hand each other so that they can go on with a sequence: finished
//! decisions, the entries that a removal of a key names, and the way that a
//! change of the list leads down.
//!
//! None of it is taken on the sender's word. A decision shows its votes, an
//! entry its signature, and each step down is a hash.

use std::collections::BTreeSet;

use myko_entry::{
    ChainHead, Decision, DecisionId, Delivery, Finished, Message, NodeId, OtherList, PrincipalId,
    Signer, StepDown,
};
use myko_journal::{Journal, JournalError, Note};

use super::{Node, WriteError, deciding::Outcome, deciding::Step, deciding::unreadable};
use crate::{line::Line, standing::engine::Engine};

/// How much a node hands on at once when nobody set it.
pub const PART: usize = 1 << 20;

/// Two finished changes of one list. Voters of that list broke the rules, and
/// nothing tells here which of the two to follow. A node keeps to the one that
/// it held first. An operator reads this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoLists {
    pub owner: PrincipalId,
    pub list: DecisionId,
    /// The one that this node keeps to.
    pub held: DecisionId,
    pub other: DecisionId,
}

/// The way down from the change that ended a list, as far as this node was
/// shown it.
pub struct Descent {
    end: DecisionId,
    on: BTreeSet<DecisionId>,
    at: DecisionId,
}

/// Whether a decision lies below the change that this node holds to have ended
/// its list.
enum Below {
    Yes,
    No,
    /// The decision to ask further down from.
    NotShown(DecisionId),
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Sets how many bytes of decisions or of entries this node hands on in one
    /// message. One item goes in any case.
    pub const fn set_part(&mut self, bytes: usize) {
        self.part = bytes;
    }

    /// The lists that two finished changes follow.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn two_lists(&self) -> Result<Vec<TwoLists>, JournalError> {
        self.running()?;
        Ok(self.engine.other_lists())
    }

    /// Whether the voters' line may go on with `decision`, which is right above
    /// its newest. The list there may have ended, as an entry told this node.
    /// Then only what the end of the list leads down to was decided under it.
    /// `after` are decisions that came along, each above the one before.
    fn is_below_the_end(&self, line: &Line, decision: &Decision, after: &[Finished]) -> Below {
        let list = line.list().0;
        let Some(end) = self.engine.next_list(&list) else {
            return Below::Yes;
        };
        let descent = self
            .deciding
            .descents
            .get(&line.owner())
            .filter(|descent| descent.end == end);
        let is_on = |decision: &Decision| {
            let id = decision.id();
            self.engine.is_below_the_end(&list, &id) == Some(true)
                || descent.is_some_and(|descent| descent.on.contains(&id))
        };
        let mut at = decision;
        let mut after = after.iter().map(|finished| &finished.decision);
        loop {
            if is_on(at) {
                return Below::Yes;
            }
            match after.next() {
                Some(above) if above.below() == at.id() => at = above,
                _ => break,
            }
        }
        if self.engine.is_below_the_end(&list, &decision.id()) == Some(false) {
            return Below::No;
        }
        match descent {
            Some(descent) if line.place_of(&descent.at).is_some() => Below::No,
            Some(descent) => Below::NotShown(descent.at),
            None => Below::NotShown(self.engine.lowest_below_the_end(&list).unwrap_or(end)),
        }
    }

    /// Whether this node goes on with `finished`, of which `after` came along.
    /// If it does not, the step says what it asks for or tells.
    pub(super) fn follows(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        finished: &Finished,
        after: &[Finished],
    ) -> Result<Result<(), Step>, JournalError> {
        let Some(voter) = self.deciding.known(&owner) else {
            return Ok(Err(Step::default()));
        };
        let line = &voter.line;
        let decision = &finished.decision;
        let Some(place) = line.place_of(&decision.below()) else {
            return Ok(Ok(()));
        };
        if line.place_of(&decision.id()).is_some() {
            return Ok(Ok(()));
        }
        let (list, nodes) = line.list_at(place);
        if decision.list().is_some()
            && self
                .engine
                .next_list(&list)
                .is_some_and(|next| next != decision.id())
            && finished.verify(list, nodes).is_ok()
        {
            return Ok(Err(self.holds_another(owner, list, finished)?));
        }
        if decision.below() != line.newest() || decision.under() != list {
            return Ok(Ok(()));
        }
        Ok(match self.is_below_the_end(line, decision, after) {
            Below::Yes => Ok(()),
            Below::No => Err(Step::default()),
            Below::NotShown(at) => {
                let to = line.newest();
                if let Some(end) = self.engine.next_list(&list) {
                    let descent = Descent {
                        end,
                        on: BTreeSet::new(),
                        at,
                    };
                    let known = self.deciding.descents.entry(owner).or_insert(descent);
                    if known.end != end {
                        *known = Descent {
                            end,
                            on: BTreeSet::new(),
                            at,
                        };
                    }
                }
                Err(Step::sending(
                    from,
                    Message::Leads {
                        owner,
                        from: at,
                        to,
                    },
                ))
            }
        })
    }

    /// Keeps a second change of `list` as proof that voters broke the rules.
    pub(super) fn holds_another(
        &mut self,
        owner: PrincipalId,
        list: DecisionId,
        finished: &Finished,
    ) -> Result<Step, JournalError> {
        let other = finished.decision.id();
        let Some(held) = self.engine.next_list(&list) else {
            return Ok(Step::default());
        };
        let two = TwoLists {
            owner,
            list,
            held,
            other,
        };
        if self.engine.other_lists().contains(&two) {
            return Ok(Step::default());
        }
        self.store(vec![Note {
            name: OtherList::name(&other),
            value: finished.encode(),
        }])?;
        self.engine.know_another(owner, list, other);
        Ok(Outcome::TwoLists(two).into())
    }

    /// Whether `to` votes for `owner` as far as this node knows, or will.
    fn is_welcome(&self, owner: PrincipalId, to: &NodeId) -> bool {
        self.deciding
            .known(&owner)
            .is_some_and(|voter| voter.line.list().1.voter(to).is_some())
            || self.deciding.wants_as_voter(&owner, to)
    }

    /// The finished decisions above `finished` that `to` may have. Whoever
    /// voted on a place may, and so may a node that is about to be added.
    pub(super) fn brings_only(
        &self,
        owner: PrincipalId,
        to: NodeId,
        finished: DecisionId,
    ) -> Result<Option<(NodeId, Message)>, JournalError> {
        let Some((voter, from)) = self
            .deciding
            .known(&owner)
            .and_then(|voter| Some((voter, voter.line.place_of(&finished)?)))
        else {
            return Ok(None);
        };
        let line = &voter.line;
        let is_welcome = self.is_welcome(owner, &to);
        let mut above = Vec::new();
        let mut bytes = 0_usize;
        let mut more = false;
        for place in from..line.height() {
            if !is_welcome && !line.is_owed(&to, place) {
                break;
            }
            if bytes >= self.part && !above.is_empty() {
                more = true;
                break;
            }
            let note = self.finished_note(owner, place.saturating_add(1))?;
            bytes = bytes.saturating_add(note.len());
            above.push(Finished::decode(&note).map_err(unreadable)?);
        }
        let message = Message::Decisions { owner, above, more };
        Ok(match &message {
            Message::Decisions { above, .. } if above.is_empty() => None,
            _ => Some((to, message)),
        })
    }

    pub(super) fn finished_note(
        &self,
        owner: PrincipalId,
        place: u64,
    ) -> Result<Vec<u8>, JournalError> {
        self.journal
            .note(&Finished::name(owner, place))?
            .ok_or_else(|| unreadable("a finished decision is gone"))
    }

    /// Asks `to` for the entries up to `head`.
    pub(super) fn asks_for_entries(
        &self,
        owner: PrincipalId,
        to: impl IntoIterator<Item = NodeId>,
        head: ChainHead,
    ) -> Step {
        let after = self
            .engine
            .tip(&head.chain)
            .filter(|tip| tip.number < head.number);
        let ask = Message::Lacks { owner, head, after };
        to.into_iter()
            .map(|to| (to, ask.clone()))
            .collect::<Vec<_>>()
            .into()
    }

    /// Hands `to` the entries of a chain up to `head`, the lowest first. One
    /// that needs more asks again from the last of them.
    pub(super) fn brings_entries(
        &self,
        owner: PrincipalId,
        to: NodeId,
        head: ChainHead,
        after: Option<ChainHead>,
    ) -> Result<Step, JournalError> {
        let is_the_owners = self
            .engine
            .opening(&head.chain)
            .and_then(|(_, root)| self.engine.owner(&root).ok())
            .is_some_and(|of| of.id == owner);
        if !is_the_owners || !self.is_welcome(owner, &to) {
            return Ok(Step::default());
        }
        let mut way = Vec::new();
        let mut at = self.engine.linked_at(&head);
        while let Some(kept) = at.filter(|kept| after.is_none_or(|after| after != kept.head())) {
            way.push(kept.id);
            at = kept.before.and_then(|before| self.engine.kept(&before));
        }
        let mut entries: Vec<Delivery> = Vec::new();
        let mut bytes = 0_usize;
        for id in way.iter().rev() {
            if bytes >= self.part && !entries.is_empty() {
                break;
            }
            let Some(record) = self.journal.entry(id)? else {
                break;
            };
            let entry = record.delivery().clone();
            bytes = bytes.saturating_add(entry.encode().len());
            entries.push(entry);
        }
        Ok(if entries.is_empty() {
            Step::default()
        } else {
            Step::sending(
                to,
                Message::Entries {
                    owner,
                    head,
                    entries,
                },
            )
        })
    }

    /// Takes entries that lead to `head`, as it takes any. Once it holds them
    /// all, it goes on with what it lacked them for.
    pub(super) fn takes_entries(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        head: ChainHead,
        entries: Vec<Delivery>,
    ) -> Result<Step, WriteError> {
        let mut last = None;
        for entry in entries {
            if entry.header().chain() != head.chain {
                return Ok(Step::default());
            }
            let id = entry.header().id();
            let _ = self.receive(&entry.encode())?;
            last = self.engine.kept(&id).map(crate::standing::Kept::head);
        }
        if self.engine.linked_at(&head).is_some() {
            let mut step = self.falls_behind(owner, from);
            step.join(self.go_on(owner)?);
            return Ok(step);
        }
        let after = last.filter(|last| self.engine.linked_at(last).is_some());
        Ok(after.map_or_else(Step::default, |after| {
            Step::sending(
                from,
                Message::Lacks {
                    owner,
                    head,
                    after: Some(after),
                },
            )
        }))
    }

    /// Shows `asker` which decisions `from` leads down to, as far as `to`.
    pub(super) fn shows_the_way(
        &self,
        owner: PrincipalId,
        asker: NodeId,
        from: DecisionId,
        to: DecisionId,
    ) -> Result<Step, JournalError> {
        let Some(line) = self.deciding.known(&owner).map(|voter| &voter.line) else {
            return Ok(Step::default());
        };
        let (Some(top), Some(bottom)) = (line.place_of(&from), line.place_of(&to)) else {
            return Ok(Step::default());
        };
        if !self.is_welcome(owner, &asker) && !line.is_owed(&asker, bottom) {
            return Ok(Step::default());
        }
        let mut steps: Vec<StepDown> = Vec::new();
        let mut bytes = 0_usize;
        for place in (bottom..top).rev() {
            if bytes >= self.part && !steps.is_empty() {
                break;
            }
            let note = self.finished_note(owner, place.saturating_add(1))?;
            let finished = Finished::decode(&note).map_err(unreadable)?;
            steps.push(finished.decision.step());
            bytes = bytes.saturating_add(StepDown::BYTES);
        }
        Ok(Step::sending(asker, Message::Way { owner, from, steps }))
    }

    /// Takes the steps down from `at`. When they reach the line of this node it
    /// asks for the decisions again.
    pub(super) fn takes_the_way(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        at: DecisionId,
        steps: &[StepDown],
    ) -> Step {
        let Some(line) = self.deciding.voters.get(&owner).map(|voter| &voter.line) else {
            return Step::default();
        };
        let Some(descent) = self
            .deciding
            .descents
            .get_mut(&owner)
            .filter(|descent| descent.at == at)
        else {
            return Step::default();
        };
        for step in steps {
            if line.place_of(&descent.at).is_some() || step.from(owner) != descent.at {
                break;
            }
            descent.on.insert(descent.at);
            descent.at = step.below;
        }
        if descent.at == at {
            return Step::default();
        }
        if line.place_of(&descent.at).is_some() {
            return self.falls_behind(owner, from);
        }
        Step::sending(
            from,
            Message::Leads {
                owner,
                from: descent.at,
                to: line.newest(),
            },
        )
    }
}

impl myko_entry::Chains for Engine {
    fn leads_to(&self, head: &ChainHead, ancestor: &ChainHead) -> Option<bool> {
        Self::leads_to(self, head, ancestor)
    }

    fn holds(&self, head: &ChainHead) -> bool {
        self.linked_at(head).is_some()
    }
}
