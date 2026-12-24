//! One strict record as a person would keep it on paper: a second account of
//! what a voter answers and what a proposer proposes.
//!
//! It shares nothing with `myko_node::strict`. A round is a number and the
//! place of its proposer in the order of node ids. A change is the text of
//! its hash. Signatures are answers to "was it signed": whoever fills in the
//! question has checked them. There is one node list.

/// A round's number, and its proposer's place in the order of node ids. No
/// voter promised anything at `(0, 0)`.
pub type Round = (u64, usize);

/// One vote. A later version is a later vote, then a higher round.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cast {
    pub version: u64,
    pub round: Round,
    pub change: String,
}

/// What one voter has on its page for the record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Voter {
    /// Its own round, the highest it promised or signed in.
    pub promised: Round,
    pub cast: Option<Cast>,
    /// The newest version it knows to be finished. Zero for none.
    pub newest: u64,
}

/// What a voter says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Says {
    /// Its own round is this one, so it does not do what was asked.
    At(Round),
    /// This version is finished already.
    Newest(u64),
    /// It promises, and shows its last vote and the newest finished version.
    Promises(Option<Cast>, u64),
    Votes,
    /// No honest proposer asks this.
    No,
}

/// A proposal, with what was found out about its signatures.
#[derive(Debug, Clone)]
pub struct Proposed {
    pub round: Round,
    pub version: u64,
    pub change: String,
    /// The proposer signed this change in this round.
    pub is_signed: bool,
    /// The finished version it carries, and whether its votes prove it. Zero
    /// for none.
    pub below: (u64, bool),
    /// The last vote each promise shows, by voter. Only the promises that
    /// were signed for this round are here.
    pub shown: Vec<(usize, Option<Cast>)>,
    /// A promise in it is not signed for this round, or is there twice.
    pub has_a_bad_promise: bool,
    /// The change takes back what the version below decided.
    pub goes_back: bool,
    /// It is a level, and no majority signed that it reads it.
    pub is_unread: bool,
}

impl Voter {
    pub fn asked_to_promise(&mut self, round: Round) -> Says {
        // It goes up, and by one number at most.
        let is_next = round.0 == self.promised.0 && round.1 > self.promised.1
            || round.0 == self.promised.0.saturating_add(1);
        if !is_next || round.0 == 0 {
            return Says::At(self.promised);
        }
        self.promised = round;
        Says::Promises(self.cast.clone(), self.newest)
    }

    pub fn asked_to_vote(&mut self, asked: &Proposed, voters: usize) -> Says {
        let (below, is_proven) = asked.below;
        let is_well_formed = asked.is_signed
            && asked.version == below.saturating_add(1)
            && (below == 0 || is_proven);
        if !is_well_formed {
            return Says::No;
        }
        if self.newest >= asked.version {
            return Says::Newest(self.newest);
        }
        if self.promised > asked.round {
            return Says::At(self.promised);
        }
        let has_a_majority =
            !asked.has_a_bad_promise && asked.shown.len().saturating_mul(2) > voters;
        let highest = asked
            .shown
            .iter()
            .filter_map(|(_, cast)| cast.as_ref())
            .max();
        let is_free_or_obliged = match highest {
            None => true,
            Some(cast) if cast.version == asked.version => cast.change == asked.change,
            Some(cast) => cast.version < asked.version,
        };
        let signed_another = self.cast.as_ref().is_some_and(|cast| {
            cast.version == asked.version
                && cast.round == asked.round
                && cast.change != asked.change
        });
        let is_against_a_rule = !is_free_or_obliged || signed_another;
        if !has_a_majority || is_against_a_rule || asked.goes_back || asked.is_unread {
            return Says::No;
        }
        self.promised = asked.round;
        self.cast = Some(Cast {
            version: asked.version,
            round: asked.round,
            change: asked.change.clone(),
        });
        self.newest = self.newest.max(below);
        Says::Votes
    }
}

/// What a proposer proposes that heard `shown`, its own page included, and
/// wants `wish`.
#[must_use]
pub fn choice(
    shown: &[(Option<Cast>, u64)],
    wish: Option<&(u64, String)>,
) -> Option<(u64, String)> {
    let version = shown
        .iter()
        .map(|(_, newest)| *newest)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let highest = shown
        .iter()
        .filter_map(|(cast, _)| cast.as_ref())
        .filter(|cast| cast.version == version)
        .max();
    highest.map_or_else(
        || wish.filter(|(wanted, _)| *wanted == version).cloned(),
        |cast| Some((version, cast.change.clone())),
    )
}
