//! What a person did and can undo, worked out plainly from a set of entries.
//!
//! It shares no code with the reader that a server uses. It takes the entries
//! that stand from [`mod@crate::plain`], keeps no order and no index, and goes
//! over the whole set for each question.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, CONTROL, ChainId, Change, Content, Durable, EntryId, PrincipalId, Root, Subject,
    Undoes, WallTime,
};

use crate::{
    plain::{Plain, judged, session_holds},
    provider::Provider,
};

/// How a transaction stands at a node that holds the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Open,
    Unfinished,
    /// These parts are here as headers alone.
    Lacks(BTreeSet<EntryId>),
    Undone,
    /// Voters decided it, or it is of a control type.
    Fixed,
    /// Nothing of it is left but what is of a major above the level.
    AboveLevel,
}

/// A transaction of a person: its session and its id.
pub type Name = (EntryId, String);

struct Made {
    id: EntryId,
    number: u64,
    person: PrincipalId,
    session: EntryId,
    transaction: Option<String>,
    /// Voters decided it, or it is of a control type.
    is_fixed: bool,
    row: (String, String, Subject),
    major: u32,
    is_above: bool,
    undoes: Vec<EntryId>,
}

impl Made {
    fn name(&self) -> Name {
        let alone = || self.id.to_string();
        (self.session, self.transaction.clone().unwrap_or_else(alone))
    }
}

/// What a session said of the end of its transactions: where, and the parts.
struct Said {
    session: EntryId,
    chain: ChainId,
    number: u64,
    parts: Vec<(String, Vec<EntryId>)>,
}

/// Everything that people did in sessions under one root.
pub struct PlainUndo {
    made: Vec<Made>,
    said: Vec<Said>,
    headers: Vec<(EntryId, ChainId, u64)>,
    over: BTreeSet<EntryId>,
}

impl PlainUndo {
    #[must_use]
    pub fn of(
        set: &[Durable],
        now: WallTime,
        providers: &[Provider],
        root: Root,
        level: impl Fn(&str) -> Option<u32>,
    ) -> Self {
        let mut all = Self {
            made: Vec::new(),
            said: Vec::new(),
            headers: Vec::new(),
            over: BTreeSet::new(),
        };
        let here = judged(set, now, providers);
        for one in here.into_iter().filter(|one| one.root == root) {
            if one.plain == Plain::Header {
                all.headers.push((one.id, one.chain, one.number));
            }
            if !one.plain.is_shown() {
                continue;
            }
            match one.says {
                Some(Content::Change(change)) => {
                    all.made.extend(made(one.id, one.number, &change, &level));
                }
                Some(Content::FinishedInSession(finished)) => all.said.push(Said {
                    session: finished.session,
                    chain: one.chain,
                    number: one.number,
                    parts: finished
                        .transactions()
                        .iter()
                        .map(|one| (one.transaction.to_string(), one.entries().to_vec()))
                        .collect(),
                }),
                _ => {}
            }
        }
        let sessions: BTreeSet<EntryId> = all.made.iter().map(|made| made.session).collect();
        all.over = sessions
            .into_iter()
            .filter(|session| !session_holds(set, now, providers, *session))
            .collect();
        all
    }

    fn undoes<'a>(&'a self, undo: &'a Made) -> impl Iterator<Item = &'a Made> {
        self.made.iter().filter(|made| {
            undo.undoes.contains(&made.id)
                && !undo.is_fixed
                && !made.is_fixed
                && !undo.is_above
                && !made.is_above
                && made.major <= undo.major
                && made.person == undo.person
                && made.row == undo.row
        })
    }

    /// Whether some undo that stands took `made` back.
    fn is_taken(&self, made: &Made) -> bool {
        self.made
            .iter()
            .any(|undo| self.undoes(undo).any(|one| one.id == made.id) && !self.is_taken(undo))
    }

    /// Whether some undo that stands took the entry `id` back.
    #[must_use]
    pub fn is_undone(&self, id: &EntryId) -> bool {
        self.made
            .iter()
            .any(|made| made.id == *id && self.is_taken(made))
    }

    fn state(&self, name: &Name, parts: &[&Made]) -> State {
        if parts.iter().any(|part| part.is_fixed) {
            return State::Fixed;
        }
        let said: Vec<&Said> = self
            .said
            .iter()
            .filter(|said| said.session == name.0 && said.parts.iter().any(|(id, _)| *id == name.1))
            .collect();
        let is_said = said
            .iter()
            .any(|said| parts.iter().all(|part| part.number < said.number));
        let is_alone = parts.iter().any(|part| part.transaction.is_none());
        if !is_said && !is_alone && !self.over.contains(&name.0) {
            return State::Unfinished;
        }
        let lacks: BTreeSet<EntryId> = self
            .headers
            .iter()
            .filter(|(id, chain, number)| {
                said.iter().any(|said| {
                    said.chain == *chain
                        && *number < said.number
                        && said
                            .parts
                            .iter()
                            .any(|(of, parts)| *of == name.1 && parts.contains(id))
                })
            })
            .map(|(id, ..)| *id)
            .collect();
        if !lacks.is_empty() {
            State::Lacks(lacks)
        } else if parts.iter().all(|part| self.is_taken(part)) {
            State::Undone
        } else if parts
            .iter()
            .all(|part| part.is_above || self.is_taken(part))
        {
            State::AboveLevel
        } else {
            State::Open
        }
    }

    /// Everything `person` did, whether it took something back, and how it
    /// stands.
    #[must_use]
    pub fn done_by(&self, person: PrincipalId) -> BTreeMap<Name, (bool, State)> {
        let mut by_name: BTreeMap<Name, Vec<&Made>> = BTreeMap::new();
        for made in self.made.iter().filter(|made| made.person == person) {
            by_name.entry(made.name()).or_default().push(made);
        }
        by_name
            .into_iter()
            .map(|(name, parts)| {
                let is_undo = parts.iter().any(|part| self.undoes(part).next().is_some());
                let state = self.state(&name, &parts);
                (name, (is_undo, state))
            })
            .collect()
    }

    /// Whether the entry `id` is of a major above the level of the root.
    #[must_use]
    pub fn is_above(&self, id: &EntryId) -> bool {
        self.made.iter().any(|made| made.id == *id && made.is_above)
    }

    /// Every change that somebody made in a session.
    pub fn all(&self) -> impl Iterator<Item = EntryId> {
        self.made.iter().map(|made| made.id)
    }

    /// The parts of a transaction that are here.
    #[must_use]
    pub fn parts(&self, name: &Name) -> Vec<EntryId> {
        let parts = self.made.iter().filter(|made| made.name() == *name);
        parts.map(|made| made.id).collect()
    }
}

/// The subject with the ends of an edge at no major.
fn any_major(subject: &Subject) -> Subject {
    let mut subject = subject.clone();
    if let Subject::Edge { from, to } = &mut subject {
        from.ty.major = 0;
        to.ty.major = 0;
    }
    subject
}

fn made(
    id: EntryId,
    number: u64,
    change: &Change,
    level: impl Fn(&str) -> Option<u32>,
) -> Option<Made> {
    let ActsBy::Session { session, .. } = change.by else {
        return None;
    };
    let is_fixed = &*change.ty.package == CONTROL || change.authority.decision().is_some();
    let undoes = change
        .origin
        .as_ref()
        .and_then(|origin| origin.operation.as_ref())
        .and_then(|operation| operation.undoes.clone());
    Some(Made {
        id,
        number,
        person: change.made_for,
        session,
        transaction: change
            .origin
            .as_ref()
            .map(|origin| origin.transaction.to_string())
            .filter(|name| !is_fixed && EntryId::parse(name).is_err()),
        is_fixed,
        row: (
            change.ty.package.to_string(),
            change.ty.name.to_string(),
            any_major(&change.subject),
        ),
        major: change.ty.major,
        is_above: level(&change.ty.package).is_none_or(|level| change.ty.major > level),
        undoes: match undoes {
            Some(Undoes::Entries(entries)) => entries,
            _ => Vec::new(),
        },
    })
}
