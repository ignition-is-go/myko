//! The order in which a node stored its entries.
//!
//! A chain numbers the entries of one key under one root. A journal holds many
//! chains: the node's own under each root, and those of other nodes. Nothing in
//! an entry says which of two chains was written first. [`Ordered`] keeps that
//! here: each entry gets a [`Position`] when it is stored for the first time.
//!
//! The order is a fact of this node alone. It is in no entry, it is not signed
//! and it is never sent. No clock takes part.
//!
//! # Where it is
//!
//! In notes, written by the commit that stores the entries. A journal stores a
//! batch and its notes in one step or not at all, so no entry is on the disk
//! without its position.
//!
//! A note is named [`OWNER_NOTE`], `order/` and the first position it covers.
//! Its lines give positions to entries, one after the other:
//!
//! | Line | Says |
//! | --- | --- |
//! | `r <chain> <first> <count>` | the entries of the chain with `count` numbers from `first` on |
//! | `o <chain> <number> <entry>` | one entry, at a place that holds another one already |
//!
//! A journal that writes one chain has one line, whose count grows.
//!
//! # Entries without a position
//!
//! A journal from before the order was kept has none, and so have entries that
//! an older build stored. An open gives each of them a position after all that
//! have one: the chains by their ids, each chain by its numbers, and the
//! entries of one place by their ids. The rule reads only what is stored, so
//! an open that ends before it stored the positions gives the same ones the
//! next time. In a journal with one chain and no fork the position of an
//! entry is then its number.
//!
//! Nothing says which of two entries at one place such a build stored first.
//! Where the place has a position and none of its entries has one of its own,
//! the entry with the least id keeps the position of the place.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    num::NonZeroU64,
    sync::{
        Arc, PoisonError, RwLock, RwLockReadGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use myko_entry::{ChainId, EntryId, Sequence, Starts};

#[cfg(test)]
use crate::Shelf;
use crate::{Journal, JournalError, Note, NoteEdit, Record};

/// The first byte in the name of a note that is not the node's own. Whoever
/// holds the node keeps such notes in its journal, and the node reads none.
pub const OWNER_NOTE: u8 = 0xff;

/// After [`OWNER_NOTE`] in the name of a note of the order.
const ORDER: &[u8] = b"order/";

/// Whether a note with this name holds a part of the order.
#[must_use]
pub fn is_order_note(name: &[u8]) -> bool {
    matches!(name.split_first(), Some((&OWNER_NOTE, rest)) if rest.starts_with(ORDER))
}

/// The lines one note holds. The last note is written again with each commit
/// that adds to it, so this bounds what a commit writes for the order.
const LINES: usize = 32;

/// Where an entry stands in the order in which this node stored its entries.
/// The first one stored is at 1.
///
/// It is not a number in a chain, and neither converts into the other:
///
/// ```compile_fail
/// # use myko_entry::Sequence;
/// # use myko_journal::Position;
/// fn of(number: Sequence) -> Position {
///     number.into()
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position(NonZeroU64);

impl Position {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    /// `None` for 0, which is before every entry.
    #[must_use]
    pub const fn new(count: u64) -> Option<Self> {
        match NonZeroU64::new(count) {
            Some(count) => Some(Self(count)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl std::fmt::Display for Position {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The place in a chain that a position names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    pub chain: ChainId,
    pub number: Sequence,
    /// The entry, when the place holds more than one and this is not the one
    /// that was stored first.
    pub entry: Option<EntryId>,
}

/// Positions that follow each other: those of a run of numbers in one chain,
/// or of one entry.
#[derive(Clone, Copy)]
struct Span {
    /// The first position.
    at: u64,
    /// The first number.
    first: u64,
    count: u64,
    /// The chain, as an index into [`Order::chains`].
    chain: u32,
    /// The entry, as an index into [`Order::ones`], or [`NO_ENTRY`] for a run.
    one: u32,
}

const NO_ENTRY: u32 = u32::MAX;

/// The runs of one chain: the first number of each, with its count and its
/// first position. Entries come in any order of their numbers, so a run can
/// go before every other one.
type Stretches = BTreeMap<u64, (u64, u64)>;

#[derive(Default)]
struct Order {
    spans: Vec<Span>,
    chains: Vec<ChainId>,
    chain_of: HashMap<ChainId, u32>,
    /// The runs of each chain.
    stretches: Vec<Stretches>,
    ones: Vec<EntryId>,
    one_at: HashMap<EntryId, u64>,
    /// The position the next entry gets.
    next: u64,
}

fn failed(what: impl std::fmt::Display) -> JournalError {
    JournalError(format!("the order of the entries: {what}"))
}

impl Order {
    fn new() -> Self {
        Self {
            next: 1,
            ..Self::default()
        }
    }

    fn chain(&mut self, chain: ChainId) -> Result<u32, JournalError> {
        if let Some(index) = self.chain_of.get(&chain) {
            return Ok(*index);
        }
        let index = u32::try_from(self.chains.len())
            .ok()
            .filter(|index| *index != NO_ENTRY)
            .ok_or_else(|| failed("it holds too many chains"))?;
        self.chains.push(chain);
        self.stretches.push(Stretches::new());
        self.chain_of.insert(chain, index);
        Ok(index)
    }

    /// The position of the run that holds `number` of `chain`.
    fn of_place(&self, chain: &ChainId, number: u64) -> Option<u64> {
        let stretches = self
            .stretches
            .get(usize::try_from(*self.chain_of.get(chain)?).ok()?)?;
        let (first, (count, at)) = stretches.range(..=number).next_back()?;
        let offset = number.checked_sub(*first)?;
        (offset < *count).then(|| at.saturating_add(offset))
    }

    fn at(&self, position: u64) -> Option<Placed> {
        let after = self.spans.partition_point(|span| span.at <= position);
        let span = self.spans.get(after.checked_sub(1)?)?;
        let offset = position.checked_sub(span.at)?;
        if offset >= span.count {
            return None;
        }
        Some(Placed {
            chain: *self.chains.get(usize::try_from(span.chain).ok()?)?,
            number: Sequence::new(span.first.checked_add(offset)?)?,
            entry: (span.one != NO_ENTRY)
                .then(|| self.ones.get(usize::try_from(span.one).ok()?).copied())
                .flatten(),
        })
    }

    /// Gives the next position to the entry at `number` of `chain`. `one` names
    /// it when the place has a position already. Returns the position, and the
    /// index of the span that changed.
    fn push(
        &mut self,
        chain: ChainId,
        number: u64,
        one: Option<EntryId>,
    ) -> Result<(u64, usize), JournalError> {
        let at = self.next;
        let next = at
            .checked_add(1)
            .ok_or_else(|| failed("every position is used"))?;
        let chain = self.chain(chain)?;
        let stretches = self
            .stretches
            .get_mut(usize::try_from(chain).unwrap_or(usize::MAX))
            .ok_or_else(|| failed("a chain has no runs"))?;
        if let Some(entry) = one {
            let one = u32::try_from(self.ones.len())
                .ok()
                .filter(|index| *index != NO_ENTRY)
                .ok_or_else(|| failed("it holds too many entries of forks"))?;
            self.ones.push(entry);
            self.one_at.insert(entry, at);
            self.spans.push(Span {
                at,
                first: number,
                count: 1,
                chain,
                one,
            });
        } else if let Some(last) = self.spans.last_mut()
            && last.chain == chain
            && last.one == NO_ENTRY
            && last.first.checked_add(last.count) == Some(number)
            && let Some(stretch) = stretches.get_mut(&last.first)
        {
            last.count = last.count.saturating_add(1);
            stretch.0 = last.count;
        } else {
            stretches.insert(number, (1, at));
            self.spans.push(Span {
                at,
                first: number,
                count: 1,
                chain,
                one: NO_ENTRY,
            });
        }
        self.next = next;
        Ok((at, self.spans.len().saturating_sub(1)))
    }

    /// The notes that hold the span `from` and every one after it.
    fn notes_from(&self, from: usize) -> Vec<NoteEdit> {
        let first = from.checked_div(LINES).unwrap_or(0).saturating_mul(LINES);
        let spans = self.spans.get(first..).unwrap_or_default();
        spans
            .chunks(LINES)
            .filter_map(|lines| {
                let name = name_of(lines.first()?.at);
                let mut value = String::new();
                for span in lines {
                    let chain = self.chains.get(usize::try_from(span.chain).ok()?)?;
                    if span.one == NO_ENTRY {
                        writeln!(value, "r {chain} {} {}", span.first, span.count).ok()?;
                    } else {
                        let entry = self.ones.get(usize::try_from(span.one).ok()?)?;
                        writeln!(value, "o {chain} {} {entry}", span.first).ok()?;
                    }
                }
                Some(NoteEdit::Keep(Note {
                    name,
                    value: value.into_bytes(),
                }))
            })
            .collect()
    }

    /// The order that `notes` hold. Notes of another kind are passed over.
    fn read(notes: &[Note]) -> Result<Self, JournalError> {
        let mut order = Self::new();
        let mut kept: Vec<_> = notes
            .iter()
            .filter_map(|note| Some((position_named(&note.name)?, &note.value)))
            .collect();
        kept.sort_unstable_by_key(|(at, _)| *at);
        for (at, value) in kept {
            if at != order.next {
                return Err(failed(format!(
                    "a note begins at {at}, and the notes before it end before {}",
                    order.next
                )));
            }
            let text = std::str::from_utf8(value).map_err(|_| failed("a note is not text"))?;
            for line in text.lines() {
                order.read_line(line)?;
            }
        }
        Ok(order)
    }

    fn read_line(&mut self, line: &str) -> Result<(), JournalError> {
        let bad = || failed(format!("the line {line:?} does not read"));
        let mut words = line.split(' ');
        let (Some(kind), Some(chain), Some(number), Some(last), None) = (
            words.next(),
            words.next(),
            words.next(),
            words.next(),
            words.next(),
        ) else {
            return Err(bad());
        };
        let chain = ChainId::parse(chain).map_err(|_| bad())?;
        let number: u64 = number.parse().map_err(|_| bad())?;
        if number == 0 {
            return Err(bad());
        }
        match kind {
            "r" => {
                let count: u64 = last.parse().map_err(|_| bad())?;
                let end = number.checked_add(count).ok_or_else(bad)?;
                if count == 0 || self.next.checked_add(count).is_none() {
                    return Err(bad());
                }
                let at = self.next;
                let chain = self.chain(chain)?;
                let stretches = self
                    .stretches
                    .get_mut(usize::try_from(chain).unwrap_or(usize::MAX))
                    .ok_or_else(bad)?;
                let before = stretches.range(..=number).next_back();
                let overlaps = before
                    .is_some_and(|(first, (count, _))| first.saturating_add(*count) > number)
                    || stretches.range(number..end).next().is_some();
                if overlaps {
                    return Err(failed(format!(
                        "the line {line:?} gives a second position to a place"
                    )));
                }
                stretches.insert(number, (count, at));
                self.spans.push(Span {
                    at,
                    first: number,
                    count,
                    chain,
                    one: NO_ENTRY,
                });
                self.next = at.saturating_add(count);
            }
            "o" => {
                let entry = EntryId::parse(last).map_err(|_| bad())?;
                if self.one_at.contains_key(&entry) {
                    return Err(failed(format!(
                        "the line {line:?} gives a second position to an entry"
                    )));
                }
                self.push(chain, number, Some(entry))?;
            }
            _ => return Err(bad()),
        }
        Ok(())
    }
}

fn name_of(at: u64) -> Vec<u8> {
    let mut name = vec![OWNER_NOTE];
    name.extend_from_slice(ORDER);
    name.extend_from_slice(&at.to_be_bytes());
    name
}

/// The first position of a note of the order. `None` for any other note.
fn position_named(name: &[u8]) -> Option<u64> {
    let at = name.strip_prefix(&[OWNER_NOTE])?.strip_prefix(ORDER)?;
    Some(u64::from_be_bytes(at.try_into().ok()?))
}

/// What the handles of one journal share.
#[derive(Default)]
struct Kept {
    order: RwLock<Option<Order>>,
    /// The last position that is on the disk, or 0.
    stored: AtomicU64,
}

impl Kept {
    fn read(&self) -> RwLockReadGuard<'_, Option<Order>> {
        self.order.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An entry that has a position and is in no commit that worked yet.
struct Ahead {
    chain: ChainId,
    number: u64,
    entry: EntryId,
}

/// A journal over `J` that knows the order in which it stored its entries.
///
/// It stores through `J` and changes nothing of what `J` keeps of an entry.
/// One handle writes. [`Journal::reader`] gives handles that read, on any
/// thread, and they see a position once its commit is on the disk.
pub struct Ordered<J> {
    inner: J,
    kept: Arc<Kept>,
    /// The entries that have a position which no commit has stored, oldest
    /// first.
    ahead: Vec<Ahead>,
    ahead_at: HashMap<EntryId, u64>,
    ahead_places: HashMap<(ChainId, u64), EntryId>,
    /// The first span that the notes on the disk do not have as it is.
    unwritten: Option<usize>,
    /// Whether a commit failed, so the disk may hold more than this knows.
    is_in_doubt: bool,
    reads_only: bool,
}

impl<J: Journal> Ordered<J> {
    /// Keeps the order of `inner`. The order is read at the first call that
    /// needs it, and at [`Journal::start`]. Reading it stores a position for
    /// each entry that had none.
    pub fn new(inner: J) -> Self {
        Self {
            inner,
            kept: Arc::default(),
            ahead: Vec::new(),
            ahead_at: HashMap::new(),
            ahead_places: HashMap::new(),
            unwritten: None,
            is_in_doubt: false,
            reads_only: false,
        }
    }

    /// The journal that stores.
    pub const fn inner(&self) -> &J {
        &self.inner
    }

    pub fn into_inner(self) -> J {
        self.inner
    }

    /// Reads the order, when this handle has not. Reading it stores a
    /// position for each entry that had none.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails, or its notes do not read.
    pub fn load(&mut self) -> Result<(), JournalError> {
        self.settle()
    }

    /// The position that the next entry gets which has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not read yet.
    pub fn next(&self) -> Result<Position, JournalError> {
        self.read(|order| Position::new(order.next))?
            .ok_or_else(|| failed("a position is 0"))
    }

    fn note_unwritten(&mut self, span: usize) {
        self.unwritten = Some(self.unwritten.map_or(span, |first| first.min(span)));
    }

    /// Reads the order when this handle has not, or after a commit that
    /// failed. Entries that the journal stores without a position get one.
    fn settle(&mut self) -> Result<(), JournalError> {
        if self.reads_only {
            return self.known();
        }
        if !self.is_in_doubt && self.known().is_ok() {
            return Ok(());
        }
        let mut order = Order::read(&self.inner.notes()?)?;
        self.unwritten = None;
        if let Some(from) = self.heal(&mut order)? {
            // Stored before anything reads them, so that entries which a
            // build without the order stores later come after these.
            self.inner
                .commit_noted(Vec::new(), order.notes_from(from))?;
        }
        let stored = order.next.saturating_sub(1);
        // What a failed commit left behind has its place again, or takes the
        // next ones, which are the ones it had.
        let ahead = std::mem::take(&mut self.ahead);
        self.ahead_at.clear();
        self.ahead_places.clear();
        *self
            .kept
            .order
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(order);
        self.kept.stored.store(stored, Ordering::Release);
        self.is_in_doubt = false;
        for Ahead {
            chain,
            number,
            entry,
        } in ahead
        {
            self.place(chain, number, entry)?;
        }
        Ok(())
    }

    /// Gives a position to each stored entry that has none, see the
    /// [module](self). Returns the first span that changed.
    ///
    /// An entry that is accepted has every number before it in its chain, so
    /// the chains are walked from their first gap on, and what is past a gap
    /// is on the list of entries set aside.
    fn heal(&self, order: &mut Order) -> Result<Option<usize>, JournalError> {
        let mut found: Vec<(ChainId, u64, EntryId)> = Vec::new();
        for chain in self.inner.chains()? {
            let mut number = 1;
            loop {
                if let Some(at) = order.of_place(&chain, number) {
                    // The rest of the run is there too.
                    let after = order.at(at).and_then(|_| {
                        let spans = order.spans.partition_point(|span| span.at <= at);
                        let span = order.spans.get(spans.checked_sub(1)?)?;
                        span.first.checked_add(span.count)
                    });
                    number = after.ok_or_else(|| failed("a run has no end"))?;
                    continue;
                }
                let place = Sequence::new(number).ok_or_else(|| failed("a number is 0"))?;
                let held = self.inner.at(&chain, place)?;
                if held.is_empty() {
                    break;
                }
                found.extend(
                    held.iter()
                        .map(|record| (chain, number, record.header().id())),
                );
                number = number
                    .checked_add(1)
                    .ok_or_else(|| failed("a chain is full"))?;
            }
        }
        for record in self.inner.set_aside()? {
            let header = record.header();
            found.push((header.chain(), record.number().get(), header.id()));
        }
        let forks = self.inner.forks()?;
        for (chain, number) in &forks {
            for record in self.inner.at(chain, *number)? {
                found.push((*chain, number.get(), record.header().id()));
            }
        }
        found.sort_unstable();
        found.dedup();
        let mut unwritten: Option<usize> = None;
        // Of the entries of one place that have no position of their own, the
        // one with the least id has the position of the place.
        let mut first_at: Option<(ChainId, u64)> = None;
        for (chain, number, entry) in found {
            if order.one_at.contains_key(&entry) {
                continue;
            }
            let is_first = first_at != Some((chain, number));
            first_at = Some((chain, number));
            let one = match (order.of_place(&chain, number), is_first) {
                (Some(_), true) => continue,
                (None, true) => None,
                (_, false) => Some(entry),
            };
            let (_, span) = order.push(chain, number, one)?;
            unwritten = Some(unwritten.map_or(span, |first| first.min(span)));
        }
        Ok(unwritten)
    }

    /// The position of an entry, which it is given now when it has none.
    fn place(&mut self, chain: ChainId, number: u64, entry: EntryId) -> Result<u64, JournalError> {
        if let Some(at) = self.ahead_at.get(&entry) {
            return Ok(*at);
        }
        let mut kept = self
            .kept
            .order
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let order = kept.as_mut().ok_or_else(|| failed("it is not read yet"))?;
        if let Some(at) = order.one_at.get(&entry) {
            return Ok(*at);
        }
        let one = if let Some(at) = order.of_place(&chain, number) {
            let first = if let Some(first) = self.ahead_places.get(&(chain, number)) {
                Some(*first)
            } else {
                let place = Sequence::new(number).ok_or_else(|| failed("a number is 0"))?;
                let held = self.inner.at(&chain, place)?;
                let mut ids = held.iter().map(|record| record.header().id());
                // The one that is there and has no position of its own has
                // the position of the place.
                ids.find(|id| !order.one_at.contains_key(id))
            };
            if first.is_none_or(|first| first == entry) {
                return Ok(at);
            }
            Some(entry)
        } else {
            None
        };
        let (at, span) = order.push(chain, number, one)?;
        drop(kept);
        self.note_unwritten(span);
        self.ahead.push(Ahead {
            chain,
            number,
            entry,
        });
        self.ahead_at.insert(entry, at);
        if one.is_none() {
            self.ahead_places.insert((chain, number), entry);
        }
        Ok(at)
    }

    /// The position of each record of `batch`. One that is not stored gets
    /// the position that it has once a commit stores it. The commits that
    /// follow must store those records, in this order.
    ///
    /// A commit that fails leaves the positions as they were given: the
    /// journal then holds all of its batch or none, and the same entries get
    /// the same positions when they are committed again, also by another
    /// handle that opens the journal after that.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn stage(&mut self, batch: &[Record]) -> Result<Vec<Position>, JournalError> {
        self.settle()?;
        let mut positions = Vec::with_capacity(batch.len());
        for record in batch {
            let header = record.header();
            let at = self.place(header.chain(), record.number().get(), header.id())?;
            positions.push(Position::new(at).ok_or_else(|| failed("a position is 0"))?);
        }
        Ok(positions)
    }

    /// The last position that is on the disk. `None` for an empty journal.
    ///
    /// # Errors
    ///
    /// Returns an error if the order cannot be read.
    pub fn end(&self) -> Result<Option<Position>, JournalError> {
        self.known()?;
        Ok(Position::new(self.kept.stored.load(Ordering::Acquire)))
    }

    fn known(&self) -> Result<(), JournalError> {
        self.read(|_| ())
    }

    /// What `read` makes of the order.
    fn read<T>(&self, read: impl FnOnce(&Order) -> T) -> Result<T, JournalError> {
        let kept = self.kept.read();
        let found = kept.as_ref().map(read);
        drop(kept);
        found.ok_or_else(|| failed("it is not read yet"))
    }

    /// The place of the entry at `position`. `None` when no stored entry has
    /// that position.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not read yet.
    pub fn placed(&self, position: Position) -> Result<Option<Placed>, JournalError> {
        if position.get() > self.kept.stored.load(Ordering::Acquire) {
            return self.known().map(|()| None);
        }
        self.read(|order| order.at(position.get()))
    }

    /// The stored entry at `position`.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read, or does not hold the
    /// entry that the order names.
    pub fn at_position(&self, position: Position) -> Result<Option<Record>, JournalError> {
        let Some(placed) = self.placed(position)? else {
            return Ok(None);
        };
        let mut records = self.inner.at(&placed.chain, placed.number)?;
        if let Some(entry) = placed.entry {
            records.retain(|record| record.header().id() == entry);
        } else {
            // The one that has no position of its own has that of the place.
            self.read(|order| {
                records.retain(|record| !order.one_at.contains_key(&record.header().id()));
            })?;
        }
        let found = records.into_iter().next();
        found.map(Some).ok_or_else(|| {
            failed(format!(
                "position {position} names entry {} of {}, and the journal does not give it",
                placed.number.get(),
                placed.chain
            ))
        })
    }

    /// The position of a stored entry, by its place and its id. `None` when it
    /// has none on the disk.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not read yet.
    pub fn position_of(
        &self,
        chain: &ChainId,
        number: Sequence,
        entry: &EntryId,
    ) -> Result<Option<Position>, JournalError> {
        let at = self.read(|order| {
            let own = order.one_at.get(entry).copied();
            own.or_else(|| order.of_place(chain, number.get()))
        })?;
        let stored = self.kept.stored.load(Ordering::Acquire);
        Ok(at.filter(|at| *at <= stored).and_then(Position::new))
    }

    /// The position of the stored entry that was first at a place. An entry
    /// that came to the same place later has another one.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not read yet.
    pub fn position_at(
        &self,
        chain: &ChainId,
        number: Sequence,
    ) -> Result<Option<Position>, JournalError> {
        let at = self.read(|order| order.of_place(chain, number.get()))?;
        let stored = self.kept.stored.load(Ordering::Acquire);
        Ok(at.filter(|at| *at <= stored).and_then(Position::new))
    }
}

impl<J: Journal> Journal for Ordered<J> {
    fn start(&mut self) -> Result<Starts, JournalError> {
        let starts = self.inner.start()?;
        self.settle()?;
        Ok(starts)
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        mut notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        if self.reads_only {
            return Err(failed("a handle that reads stores nothing"));
        }
        self.stage(&batch)?;
        if !self.ahead.is_empty() {
            let stored: HashSet<_> = batch.iter().map(|record| record.header().id()).collect();
            if let Some(left) = self
                .ahead
                .iter()
                .find(|ahead| !stored.contains(&ahead.entry))
            {
                return Err(failed(format!(
                    "{} was given a position, and the commit that follows does not store it",
                    left.entry
                )));
            }
        }
        let unwritten = self.unwritten;
        let (end, order) = self.read(|order| {
            let notes = unwritten.map(|from| order.notes_from(from));
            (order.next.saturating_sub(1), notes.unwrap_or_default())
        })?;
        notes.extend(order);
        if batch.is_empty() && notes.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.inner.commit_noted(batch, notes) {
            // The disk can hold all of it. The next call reads what it holds.
            self.is_in_doubt = true;
            return Err(error);
        }
        self.ahead.clear();
        self.ahead_at.clear();
        self.ahead_places.clear();
        self.unwritten = None;
        self.kept.stored.store(end, Ordering::Release);
        Ok(())
    }

    fn reader(&self) -> Option<Self> {
        Some(Self {
            inner: self.inner.reader()?,
            kept: Arc::clone(&self.kept),
            ahead: Vec::new(),
            ahead_at: HashMap::new(),
            ahead_places: HashMap::new(),
            unwritten: None,
            is_in_doubt: false,
            reads_only: true,
        })
    }

    /// The notes that the holder stored. Those of the order are this
    /// journal's own, and are not among them.
    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        let mut notes = self.inner.notes()?;
        notes.retain(|note| !is_order_note(&note.name));
        Ok(notes)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.inner.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.inner.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.inner.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.inner.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.inner.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

#[cfg(test)]
#[allow(
    clippy::panic_in_result_fn,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::{Failure, MemoryJournal, conformance::chain_of};

    /// What `journal` gives for the positions from 1 on.
    fn order(journal: &Ordered<MemoryJournal>) -> Vec<EntryId> {
        let mut found = Vec::new();
        while let Some(record) = journal
            .at_position(Position::new(count(found.len()) + 1).unwrap())
            .unwrap()
        {
            found.push(record.header().id());
        }
        assert_eq!(
            journal.end().unwrap().map_or(0, Position::get),
            count(found.len())
        );
        found
    }

    fn count(of: usize) -> u64 {
        u64::try_from(of).unwrap()
    }

    fn opened(journal: MemoryJournal) -> Ordered<MemoryJournal> {
        let mut journal = Ordered::new(journal);
        journal.start().unwrap();
        journal
    }

    #[test]
    fn a_commit_that_fails_keeps_the_positions_it_gave() {
        for failure in [Failure::Nothing, Failure::Everything] {
            let one = chain_of(1, 4).unwrap();
            let two = chain_of(2, 4).unwrap();
            let mut journal = opened(MemoryJournal::new());
            journal.commit(vec![one[0].0.clone()]).unwrap();
            let batch = vec![two[0].0.clone(), one[1].0.clone()];
            let told = journal.stage(&batch).unwrap();
            journal.inner().fail_next(Some(failure));
            journal.commit(batch.clone()).unwrap_err();
            // Nothing of it has a position that a reader sees.
            assert_eq!(journal.end().unwrap(), Position::new(1), "{failure:?}");
            // More comes in before the next try, as into a group that waits.
            let more = vec![two[1].0.clone()];
            let mut all = batch.clone();
            all.extend(more.clone());
            assert_eq!(journal.stage(&batch).unwrap(), told, "{failure:?}");
            assert_eq!(
                journal.stage(&more).unwrap(),
                [Position::new(4).unwrap()],
                "{failure:?}"
            );
            journal.commit(all.clone()).unwrap();
            let expected: Vec<_> = std::iter::once(&one[0].0)
                .chain(&all)
                .map(|record| record.header().id())
                .collect();
            assert_eq!(order(&journal), expected, "{failure:?}");
            // Another handle on the same storage reads the same.
            let again = opened(journal.into_inner());
            assert_eq!(order(&again), expected, "{failure:?}");
        }
    }

    /// Another node's entries can come in any order of their numbers.
    #[test]
    fn entries_in_any_order_of_their_numbers_keep_the_order_they_came_in() {
        const EACH: usize = 40;
        let chains = [1, 2].map(|seed| chain_of(seed, EACH).unwrap());
        // Backwards, then the even before the odd ones, then with the least
        // number in the middle.
        let orders: [Vec<usize>; 3] = [
            (0..EACH).rev().collect(),
            (0..EACH).step_by(2).chain((1..EACH).step_by(2)).collect(),
            (EACH / 2..EACH).chain(0..EACH / 2).collect(),
        ];
        for numbers in orders {
            for size in [1, 7, EACH * 2] {
                let records: Vec<Record> = numbers
                    .iter()
                    .flat_map(|at| chains.iter().map(|chain| chain[*at].0.clone()))
                    .map(|mut record| {
                        record.shelf = Shelf::Quarantined;
                        record
                    })
                    .collect();
                let expected: Vec<_> = records.iter().map(|it| it.header().id()).collect();
                let mut journal = opened(MemoryJournal::new());
                for batch in records.chunks(size) {
                    journal.commit(batch.to_vec()).unwrap();
                }
                assert_eq!(order(&journal), expected);
                let again = opened(journal.into_inner());
                assert_eq!(order(&again), expected);
            }
        }
    }

    #[test]
    fn a_journal_that_is_opened_again_after_a_failed_commit_gives_the_same_positions() {
        for failure in [Failure::Nothing, Failure::Everything] {
            let one = chain_of(1, 4).unwrap();
            let two = chain_of(2, 4).unwrap();
            let mut journal = opened(MemoryJournal::new());
            journal.commit(vec![one[0].0.clone()]).unwrap();
            let batch = vec![two[0].0.clone(), one[1].0.clone(), two[1].0.clone()];
            let told = journal.stage(&batch).unwrap();
            journal.inner().fail_next(Some(failure));
            journal.commit(batch.clone()).unwrap_err();
            // The handle is gone, and the entries that wait are committed
            // through a new one, as a store does after its disk failed.
            let mut again = opened(journal.into_inner());
            assert_eq!(again.stage(&batch).unwrap(), told, "{failure:?}");
            again.commit(batch.clone()).unwrap();
            assert_eq!(order(&again).len(), 4, "{failure:?}");
            assert_eq!(again.stage(&batch).unwrap(), told, "{failure:?}");
        }
    }

    #[test]
    fn a_position_that_was_given_must_be_in_the_next_commit() {
        let one = chain_of(1, 3).unwrap();
        let mut journal = opened(MemoryJournal::new());
        journal
            .stage(&[one[0].0.clone(), one[1].0.clone()])
            .unwrap();
        let error = journal.commit(vec![one[0].0.clone()]).unwrap_err();
        assert!(error.0.contains("does not store it"), "{error}");
        journal
            .commit(vec![one[0].0.clone(), one[1].0.clone()])
            .unwrap();
        assert_eq!(order(&journal).len(), 2);
    }

    #[test]
    fn a_journal_that_keeps_the_order_keeps_the_journal_contract() -> Result<(), String> {
        crate::conformance(|| Ordered::new(MemoryJournal::new()), |journal| journal)
    }

    #[test]
    fn notes_that_do_not_follow_each_other_are_refused() {
        let one = chain_of(1, 2).unwrap();
        let mut journal = opened(MemoryJournal::new());
        journal.commit(vec![one[0].0.clone()]).unwrap();
        let mut plain = journal.into_inner();
        let line = String::from_utf8(plain.notes().unwrap()[0].value.clone()).unwrap();
        for (name, value, why) in [
            (name_of(5), line.clone(), "begins at 5"),
            (name_of(2), line, "second position to a place"),
            (name_of(2), "x y z w\n".to_owned(), "does not read"),
        ] {
            let note = Note {
                name: name.clone(),
                value: value.into_bytes(),
            };
            plain.commit_noted(Vec::new(), vec![note.into()]).unwrap();
            let mut journal = Ordered::new(plain);
            let error = journal.start().unwrap_err();
            assert!(error.0.contains(why), "{error}");
            plain = journal.into_inner();
            plain
                .commit_noted(Vec::new(), vec![NoteEdit::Remove(name)])
                .unwrap();
        }
        assert_eq!(order(&opened(plain)).len(), 1);
    }

    fn same(found: &[EntryId], expected: &[EntryId], seed: u64) {
        let differs = found.iter().zip(expected).position(|(one, two)| one != two);
        assert!(
            differs.is_none() && found.len() == expected.len(),
            "seed {seed}: {} positions and {} expected, the first that differs is {differs:?}",
            found.len(),
            expected.len()
        );
    }

    /// Small numbers that differ from run to run of the loop, and not from
    /// run to run of the test.
    struct Draws(u64);

    impl Draws {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from((self.0 >> 33) % count(bound)).unwrap()
        }
    }

    /// Entries of four chains come in any order, as runs, alone, out of the
    /// order of their numbers, a second time, and as forks. Commits fail both
    /// ways, the journal is opened again, and an older build stores entries
    /// beside the order. The positions are those of a plain list.
    #[test]
    #[allow(clippy::too_many_lines, reason = "one history goes through all of it")]
    fn any_order_of_commits_is_the_order_of_a_plain_list() {
        let chains: Vec<_> = (1..=4).map(|seed| chain_of(seed, 40).unwrap()).collect();
        for seed in 0..300 {
            let mut draws = Draws(seed);
            let mut journal = opened(MemoryJournal::new());
            let mut expected: Vec<EntryId> = Vec::new();
            let mut next = [0_usize; 4];
            // The number that a chain misses, as an index.
            let mut gap = [None::<usize>; 4];
            let mut waiting: Vec<Record> = Vec::new();
            // The order of what the storage holds, whatever a commit said, and
            // the next number of each chain as of then.
            let mut durable: Vec<EntryId> = Vec::new();
            let mut durable_next = (next, gap);
            for _ in 0..60 {
                // The process ends, and what waited is gone with it. An older
                // build stores the next entries, and knows of no order.
                let older = draws.below(12) == 0;
                if older {
                    expected.clone_from(&durable);
                    waiting.clear();
                    (next, gap) = durable_next;
                }
                let chain = draws.below(4);
                let mut batch = Vec::new();
                for _ in 0..=draws.below(4) {
                    let record = match draws.below(10) {
                        // One that is there already, on another shelf.
                        0 if next[chain] > 0 => {
                            let (record, _) = &chains[chain][draws.below(next[chain])];
                            Record::new(record.durable().clone(), Shelf::Held)
                        }
                        // A second entry at a place that is taken.
                        // NOTE(ts): of two entries at one place that an older
                        // build left without a position, nothing says which
                        // came first.
                        1 if next[chain] > 1 && !older => chains[chain]
                            [1 + draws.below(next[chain] - 1)]
                        .1
                        .clone()
                        .unwrap(),
                        // One past the next number. It waits for the one
                        // before it, as a node has it, and that one is next.
                        2 if next[chain] + 2 < 40 && gap[chain].is_none() => {
                            gap[chain] = Some(next[chain]);
                            next[chain] += 2;
                            let (record, _) = &chains[chain][next[chain] - 1];
                            Record::new(record.durable().clone(), Shelf::Quarantined)
                        }
                        _ if gap[chain].is_some() => {
                            let at = gap[chain].take().unwrap();
                            chains[chain][at].0.clone()
                        }
                        _ if next[chain] < 40 => {
                            next[chain] += 1;
                            chains[chain][next[chain] - 1].0.clone()
                        }
                        _ => continue,
                    };
                    batch.push(record);
                }
                if older {
                    let mut plain = journal.into_inner();
                    plain.commit(batch.clone()).unwrap();
                    // They come after all that have a position, by chain and
                    // number.
                    let mut late: Vec<_> = batch
                        .iter()
                        .map(|record| {
                            let header = record.header();
                            (header.chain(), record.number(), header.id())
                        })
                        .filter(|(_, _, id)| !expected.contains(id))
                        .collect();
                    late.sort();
                    late.dedup();
                    journal = opened(plain);
                    expected.extend(late.into_iter().map(|(_, _, id)| id));
                    durable.clone_from(&expected);
                    durable_next = (next, gap);
                    same(&order(&journal), &expected, seed);
                    continue;
                }
                let told = journal.stage(&batch).unwrap();
                for (record, told) in batch.iter().zip(&told) {
                    let id = record.header().id();
                    let at = expected.iter().position(|held| *held == id);
                    let at = at.unwrap_or_else(|| {
                        expected.push(id);
                        expected.len() - 1
                    });
                    assert_eq!(told.get(), count(at) + 1, "seed {seed}");
                }
                waiting.extend(batch);
                if waiting.is_empty() {
                    continue;
                }
                let failure = match draws.below(8) {
                    0 => Some((Failure::Nothing, false)),
                    1 => Some((Failure::Everything, false)),
                    2 => Some((Failure::Everything, true)),
                    3 => continue,
                    _ => None,
                };
                if let Some((failure, opens_again)) = failure {
                    journal.inner().fail_next(Some(failure));
                    journal.commit(waiting.clone()).unwrap_err();
                    if failure == Failure::Everything {
                        durable.clone_from(&expected);
                        durable_next = (next, gap);
                    }
                    if opens_again {
                        journal = opened(journal.into_inner());
                    }
                } else {
                    journal.commit(std::mem::take(&mut waiting)).unwrap();
                    durable.clone_from(&expected);
                    durable_next = (next, gap);
                    same(&order(&journal), &expected, seed);
                }
            }
            journal.commit(std::mem::take(&mut waiting)).unwrap();
            same(&order(&journal), &expected, seed);
            let again = opened(journal.into_inner());
            same(&order(&again), &expected, seed);
        }
    }
}
