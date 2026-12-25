//! One owner's sequence as a person would keep it on paper: a second account
//! of what a voter answers and of what a proposer may propose.
//!
//! It is the voter of `model/federation/sequence.py`, sentence by sentence,
//! and shares nothing with `myko_node`. A decision is a name and what it
//! changes. A node is its place in the order of node ids, and its admission is
//! a number that goes up. Signatures are not here: whoever fills in the
//! question has checked them.

use std::collections::BTreeMap;

/// A round's number, and its proposer.
pub type Round = (u64, usize);

/// The voters that a list names, each with the admission it is named with.
pub type List = BTreeMap<usize, u32>;

/// A change of one record, on top of the decision that changed it last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub record: String,
    pub version: u64,
    pub last: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub name: String,
    pub below: String,
    pub list: Option<List>,
    pub changes: Vec<Change>,
}

/// A vote for a decision, in a round under the list with this name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cast {
    pub list: String,
    pub round: Round,
    pub decision: Decision,
}

/// What a promise shows: the newest finished decision, and the kept vote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub finished: String,
    pub kept: Option<(Round, String)>,
}

#[derive(Debug, Clone)]
pub struct Proposed {
    pub list: String,
    pub round: Round,
    pub decision: Decision,
    pub promises: BTreeMap<usize, Shown>,
}

/// What a voter says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Says {
    Promises(Shown),
    Votes(String),
    /// Its own round, which is why it does not do what was asked.
    At(Option<Round>),
    /// The finished decisions above the one that it was shown.
    Hands(Vec<String>),
    /// It lacks a decision that it was shown. This is its newest one.
    LacksAfter(String),
    /// No honest node asks this.
    No(&'static str),
}

/// What one voter has on its page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Voter {
    pub node: usize,
    pub admission: u32,
    pub founding: (String, List),
    /// The finished decisions from the first place on.
    pub line: Vec<Decision>,
    /// Its own round, and the list that it is under.
    pub round: Option<(String, Round)>,
    pub vote: Option<Cast>,
    /// The decision that its last statement of receipts is above.
    pub stated: Option<String>,
}

impl Voter {
    #[must_use]
    pub const fn new(node: usize, founding: (String, List)) -> Self {
        Self {
            node,
            admission: 0,
            founding,
            line: Vec::new(),
            round: None,
            vote: None,
            stated: None,
        }
    }

    #[must_use]
    pub fn newest(&self) -> &str {
        self.line.last().map_or(&self.founding.0, |one| &one.name)
    }

    /// The list in force for the next place, by the name of its decision.
    #[must_use]
    pub fn list(&self) -> (&str, &List) {
        self.line
            .iter()
            .rev()
            .find_map(|one| Some((one.name.as_str(), one.list.as_ref()?)))
            .unwrap_or((&self.founding.0, &self.founding.1))
    }

    /// How many decisions there are up to this one. `None` when it lacks it.
    #[must_use]
    pub fn place(&self, name: &str) -> Option<usize> {
        if name == self.founding.0 {
            return Some(0);
        }
        let place = self.line.iter().position(|one| one.name == name)?;
        place.checked_add(1)
    }

    /// It votes when the list in force names it as it is now.
    #[must_use]
    pub fn votes(&self) -> bool {
        self.list().1.get(&self.node) == Some(&self.admission)
    }

    #[must_use]
    pub fn own_round(&self) -> Option<Round> {
        let (list, round) = self.round.as_ref()?;
        (list == self.list().0).then_some(*round)
    }

    /// The vote that is still open.
    #[must_use]
    pub fn kept(&self) -> Option<&Cast> {
        self.vote
            .as_ref()
            .filter(|cast| cast.decision.below == self.newest() && cast.list == self.list().0)
    }

    #[must_use]
    pub fn is_stating(&self) -> bool {
        self.stated.as_deref() == Some(self.newest())
    }

    /// The version of `record`, and the decision that made it.
    #[must_use]
    pub fn last(&self, record: &str) -> (u64, &str) {
        self.line
            .iter()
            .rev()
            .find_map(|one| {
                let change = one.changes.iter().find(|one| one.record == record)?;
                Some((change.version, one.name.as_str()))
            })
            .unwrap_or((0, &self.founding.0))
    }

    /// What it hands to `to`, which holds the first `known` decisions.
    fn hands(&self, to: usize, known: usize) -> Option<Says> {
        let is_on_the_list = self.list().1.contains_key(&to);
        let above: Vec<_> = self
            .line
            .iter()
            .skip(known)
            .map(|one| one.name.clone())
            .collect();
        (is_on_the_list && !above.is_empty()).then_some(Says::Hands(above))
    }

    pub fn asked_to_promise(
        &mut self,
        from: usize,
        list: &str,
        round: Round,
        finished: &str,
    ) -> Vec<Says> {
        let Some(known) = self.place(finished) else {
            return vec![Says::LacksAfter(self.newest().to_owned())];
        };
        if !self.list().1.contains_key(&from) {
            return Vec::new();
        }
        let mut says: Vec<_> = self.hands(from, known).into_iter().collect();
        if list != self.list().0 || !self.votes() {
            return says;
        }
        let own = self.own_round().unwrap_or((0, 0));
        // It goes up, and by one number at most.
        let is_next = round > own && round.0 <= own.0.saturating_add(1);
        if is_next {
            self.round = Some((list.to_owned(), round));
            says.push(Says::Promises(self.shows()));
        } else {
            says.push(Says::At(self.own_round()));
        }
        says
    }

    /// What it shows in a promise now.
    #[must_use]
    pub fn shows(&self) -> Shown {
        Shown {
            finished: self.newest().to_owned(),
            kept: self
                .kept()
                .map(|cast| (cast.round, cast.decision.name.clone())),
        }
    }

    pub fn asked_to_vote(&mut self, from: usize, asked: &Proposed) -> Option<Says> {
        let decision = &asked.decision;
        let Some(known) = self.place(&decision.below) else {
            return Some(Says::LacksAfter(self.newest().to_owned()));
        };
        if !self.list().1.contains_key(&from) {
            return None;
        }
        if decision.below != self.newest() {
            return self.hands(from, known);
        }
        if !self.votes() {
            return None;
        }
        let (list, voters) = self.list();
        if asked.list != list {
            return Some(Says::No("it is under another list"));
        }
        if let Some(own) = self.own_round().filter(|own| *own > asked.round) {
            return Some(Says::At(Some(own)));
        }
        let promised = asked.promises.keys().filter(|by| voters.contains_key(by));
        if promised.count().saturating_mul(2) <= voters.len() {
            return Some(Says::No("no majority promised"));
        }
        let of_this_place = asked
            .promises
            .values()
            .filter(|shown| shown.finished == decision.below);
        let highest = of_this_place
            .filter_map(|shown| shown.kept.as_ref())
            .max_by_key(|(round, _)| *round);
        if highest.is_some_and(|(_, name)| *name != decision.name) {
            return Some(Says::No("a promise binds it to another one"));
        }
        if self
            .kept()
            .is_some_and(|cast| cast.round == asked.round && cast.decision.name != decision.name)
        {
            return Some(Says::No("it is a second one in the round"));
        }
        let is_stale = |change: &Change| {
            let (version, decided) = self.last(&change.record);
            change.last != decided || Some(change.version) != version.checked_add(1)
        };
        if decision.changes.iter().any(is_stale) {
            return Some(Says::No("a change is not on top of the last one"));
        }
        self.round = Some((asked.list.clone(), asked.round));
        self.vote = Some(Cast {
            list: asked.list.clone(),
            round: asked.round,
            decision: decision.clone(),
        });
        Some(Says::Votes(decision.name.clone()))
    }

    /// Takes finished decisions, each above the one before. It keeps one only
    /// with every one below it.
    pub fn told(&mut self, above: &[Decision]) {
        for one in above {
            if self.place(&one.name).is_none() {
                if one.below != self.newest() {
                    return;
                }
                self.line.push(one.clone());
            }
        }
    }

    /// It is asked to state something above `finished`. `None` when it does.
    #[must_use]
    pub fn asked_to_state(&self, from: usize, finished: &str) -> Option<Vec<Says>> {
        let Some(known) = self.place(finished) else {
            return Some(vec![Says::LacksAfter(self.newest().to_owned())]);
        };
        if !self.list().1.contains_key(&from) {
            return Some(Vec::new());
        }
        if finished != self.newest() {
            return Some(self.hands(from, known).into_iter().collect());
        }
        None
    }
}
