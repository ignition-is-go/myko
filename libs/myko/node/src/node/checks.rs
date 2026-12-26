//! The checks of a page that need nothing of the node, done by many at once.

use std::{
    collections::BTreeMap,
    iter::Peekable,
    sync::{Mutex, PoisonError},
};

use myko_entry::{ChainId, PublicKey, Root, SignedHeader, Signer, Unsound, Unverified, Verified};
use myko_journal::Journal;

use super::Node;
use crate::standing::Kept;

/// An entry on its way in, of which the signature may have been checked.
pub(super) enum Arrived {
    Unchecked(Unverified),
    Checked(Verified),
}

impl From<Unverified> for Arrived {
    fn from(unverified: Unverified) -> Self {
        Self::Unchecked(unverified)
    }
}

impl Arrived {
    pub(super) const fn header(&self) -> &SignedHeader {
        match self {
            Self::Unchecked(unverified) => unverified.header(),
            Self::Checked(verified) => verified.header(),
        }
    }

    pub(super) const fn is_full(&self) -> bool {
        match self {
            Self::Unchecked(unverified) => unverified.is_full(),
            Self::Checked(verified) => {
                matches!(verified.delivery(), myko_entry::Delivery::Full(_))
            }
        }
    }

    /// Checks it against the key of its chain, unless that was done.
    pub(super) fn verify(self, key: &PublicKey) -> Result<Verified, Unsound> {
        match self {
            Self::Checked(verified) if verified.key() == *key => Ok(verified),
            Self::Checked(verified) => Unverified::from(verified.delivery().clone()).verify(key),
            Self::Unchecked(unverified) => unverified.verify(key),
        }
    }
}

type Slot = Mutex<Option<Unverified>>;
type Job = Option<(Slot, Option<PublicKey>, Mutex<Option<Verified>>)>;

/// What it takes to read one entry, however short it is.
const EACH: usize = size_of::<(&[u8], Slot, Job, Option<Arrived>)>();

/// Takes entries off a page that take about `room` bytes of memory to read, and
/// one at the least.
pub(super) fn next_slice<'a>(
    left: &mut Peekable<impl Iterator<Item = &'a [u8]>>,
    room: usize,
) -> Vec<&'a [u8]> {
    // NOTE(ts): each is held as it came and as it was read.
    let cost = |bytes: &[u8]| bytes.len().saturating_mul(2).saturating_add(EACH);
    let mut slice: Vec<&[u8]> = left.next().into_iter().collect();
    let mut taken = slice.first().map_or(0, |bytes| cost(bytes));
    while let Some(bytes) = left.next_if(|bytes| taken.saturating_add(cost(bytes)) <= room) {
        taken = taken.saturating_add(cost(bytes));
        slice.push(bytes);
    }
    slice
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Reads some entries of a page of `root`, in its order. With
    /// [`crate::Hands`] the signatures are checked too, of those that this node
    /// would check one after another: what it copies, does not hold and knows
    /// the key for. One that is not sound comes back unchecked, and is refused
    /// where it is taken in. `None` stands for what cannot be read.
    pub(super) fn read_page(&self, root: &Root, entries: &[&[u8]]) -> Vec<Option<Arrived>> {
        let read = |bytes: &&[u8]| Unverified::decode(bytes).ok();
        let Some(hands) = self.hands.as_ref().filter(|_| entries.len() > 1) else {
            let all = entries.iter().map(read);
            return all.map(|one| one.map(Arrived::from)).collect();
        };
        let slots: Vec<Slot> = entries.iter().map(|_| Mutex::default()).collect();
        let put = |slot: &Mutex<_>, one| {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = one;
        };
        hands.each(entries.len(), &|at| {
            if let (Some(bytes), Some(slot)) = (entries.get(at), slots.get(at)) {
                put(slot, read(bytes));
            }
        });
        let mut opened: BTreeMap<ChainId, (PublicKey, Root)> = BTreeMap::new();
        let jobs: Vec<Job> = slots
            .into_iter()
            .map(|slot| {
                let one = slot.into_inner().unwrap_or_else(PoisonError::into_inner)?;
                let (header, chain) = (one.header(), one.header().chain());
                if let Some(opening) = header.opening() {
                    opened.insert(chain, opening);
                }
                let known = opened.get(&chain).copied();
                let key = known
                    .or_else(|| self.opening_of(&chain))
                    .filter(|(_, under)| under == root && self.is_copied(under))
                    .filter(|_| !self.engine.kept(&header.id()).is_some_and(Kept::is_full))
                    .map(|(key, _)| key);
                Some((Mutex::new(Some(one)), key, Mutex::new(None)))
            })
            .collect();
        hands.each(jobs.len(), &|at| {
            if let Some(Some((from, Some(key), to))) = jobs.get(at) {
                let one = from.lock().unwrap_or_else(PoisonError::into_inner).take();
                *to.lock().unwrap_or_else(PoisonError::into_inner) =
                    one.and_then(|one| one.verify(key).ok());
            }
        });
        entries
            .iter()
            .zip(jobs)
            .map(|(bytes, job)| {
                let (unchecked, _, checked) = job?;
                let checked = checked.into_inner().unwrap_or_else(PoisonError::into_inner);
                let left = unchecked
                    .into_inner()
                    .unwrap_or_else(PoisonError::into_inner);
                let left = || left.or_else(|| read(bytes)).map(Arrived::Unchecked);
                checked.map(Arrived::Checked).or_else(left)
            })
            .collect()
    }
}
