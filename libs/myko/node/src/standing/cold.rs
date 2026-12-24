//! Which entries the engine left on the disk.
//!
//! A run is a stretch of one chain whose entries are accepted changes that
//! rest on one statement, or on none. It takes the same room however long it
//! is, so what the engine keeps follows the entries that can still change
//! and not the ones that were written.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{ChainId, EntryId, Sequence};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub last: Sequence,
    /// The statement that lets every entry of the run stand. `None` for the
    /// entries of a designated node.
    pub by: Option<EntryId>,
}

#[derive(Default)]
pub struct Cold {
    /// The runs of each chain by their first number.
    runs: BTreeMap<ChainId, BTreeMap<Sequence, Run>>,
    /// The chains that had a run resting on a statement.
    by: BTreeMap<EntryId, BTreeSet<ChainId>>,
    changed: BTreeSet<(ChainId, Sequence)>,
}

/// Every number from `first` to `last`.
fn numbers(first: Sequence, last: Sequence) -> impl Iterator<Item = Sequence> {
    std::iter::successors(Some(first), |number| number.next()).take_while(move |at| *at <= last)
}

impl Cold {
    pub fn of(runs: Vec<(ChainId, Sequence, Run)>) -> Self {
        let mut cold = Self::default();
        for (chain, first, run) in runs {
            if let Some(by) = run.by {
                cold.by.entry(by).or_default().insert(chain);
            }
            cold.runs.entry(chain).or_default().insert(first, run);
        }
        cold
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// The run that holds `number`, with its first number.
    fn run(&self, chain: &ChainId, number: Sequence) -> Option<(Sequence, Run)> {
        let (first, run) = self.runs.get(chain)?.range(..=number).next_back()?;
        (run.last >= number).then_some((*first, *run))
    }

    /// The statement that the entry of `chain` with this number rests on,
    /// when it lies in a run.
    pub fn holds(&self, chain: &ChainId, number: Sequence) -> Option<Option<EntryId>> {
        self.run(chain, number).map(|(_, run)| run.by)
    }

    fn put(&mut self, chain: ChainId, first: Sequence, run: Option<Run>) {
        self.changed.insert((chain, first));
        let runs = self.runs.entry(chain).or_default();
        match run {
            Some(run) => {
                runs.insert(first, run);
            }
            None => {
                runs.remove(&first);
                if runs.is_empty() {
                    self.runs.remove(&chain);
                }
            }
        }
    }

    pub fn add(&mut self, chain: ChainId, number: Sequence, by: Option<EntryId>) {
        if let Some(by) = by {
            self.by.entry(by).or_default().insert(chain);
        }
        let first = number
            .previous()
            .and_then(|previous| self.run(&chain, previous))
            .filter(|(_, run)| run.by == by)
            .map_or(number, |(first, _)| first);
        let next = number
            .next()
            .and_then(|next| Some((next, self.run(&chain, next)?.1)))
            .filter(|(_, run)| run.by == by);
        let last = next.map_or(number, |(_, run)| run.last);
        if let Some((next, _)) = next {
            self.put(chain, next, None);
        }
        self.put(chain, first, Some(Run { last, by }));
    }

    /// Takes one entry out of its run. Returns what the run rests on.
    pub fn take(&mut self, chain: &ChainId, number: Sequence) -> Option<Option<EntryId>> {
        let (first, run) = self.run(chain, number)?;
        match number.previous().filter(|last| *last >= first) {
            Some(last) => self.put(*chain, first, Some(Run { last, by: run.by })),
            None => self.put(*chain, first, None),
        }
        if let Some(next) = number.next().filter(|next| *next <= run.last) {
            self.put(*chain, next, Some(run));
        }
        Some(run.by)
    }

    /// The numbers in the runs of `chain` from `number` on.
    pub fn from(&self, chain: &ChainId, number: Sequence) -> Vec<Sequence> {
        self.runs
            .get(chain)
            .into_iter()
            .flatten()
            .filter(|(_, run)| run.last >= number)
            .flat_map(|(first, run)| numbers((*first).max(number), run.last))
            .collect()
    }

    /// The places in every run that rests on `statement`.
    pub fn resting_on(&self, statement: &EntryId) -> Vec<(ChainId, Sequence)> {
        self.by
            .get(statement)
            .into_iter()
            .flatten()
            .filter_map(|chain| Some((chain, self.runs.get(chain)?)))
            .flat_map(|(chain, runs)| runs.iter().map(move |(first, run)| (chain, first, run)))
            .filter(|(_, _, run)| run.by == Some(*statement))
            .flat_map(|(chain, first, run)| {
                numbers(*first, run.last).map(move |number| (*chain, number))
            })
            .collect()
    }

    /// Whether the runs and the `linked` numbers of `chain` cover every number
    /// from the first to the last once.
    pub fn is_whole(&self, chain: &ChainId, linked: Vec<Sequence>) -> bool {
        let mut spans: Vec<(Sequence, Sequence)> =
            linked.into_iter().map(|number| (number, number)).collect();
        spans.extend(
            self.runs
                .get(chain)
                .into_iter()
                .flatten()
                .map(|(first, run)| (*first, run.last)),
        );
        spans.sort_unstable();
        let mut expected = Some(Sequence::FIRST);
        spans.into_iter().all(|(first, last)| {
            let follows = expected == Some(first);
            expected = last.next();
            follows
        })
    }

    pub fn all(&self) -> Vec<(ChainId, Sequence, Option<Run>)> {
        self.runs
            .iter()
            .flat_map(|(chain, runs)| {
                runs.iter()
                    .map(move |(first, run)| (*chain, *first, Some(*run)))
            })
            .collect()
    }

    /// The runs that changed since the last call, each with what it is now.
    pub fn changed(&mut self) -> Vec<(ChainId, Sequence, Option<Run>)> {
        std::mem::take(&mut self.changed)
            .into_iter()
            .map(|(chain, first)| {
                let run = self.runs.get(&chain).and_then(|runs| runs.get(&first));
                (chain, first, run.copied())
            })
            .collect()
    }
}
