//! Storage that refuses bytes it did not write.
//!
//! redb checks no checksum when it reads a page of an open file. A page that
//! the disk returns with other bytes than it was given can make redb panic,
//! once more while it unwinds, which ends the process, or answer as if
//! something were not there. So [`Checked`] keeps a checksum of every block in
//! memory, taken as the storage is opened and at each write, and a read that
//! does not match it is an error like any other of the disk. redb takes no
//! further call after one.

use std::{
    io::{Error, ErrorKind},
    ops::Bound,
    sync::{PoisonError, RwLock},
};

use redb::{BackendError, StorageBackend};
use xxhash_rust::xxh3::xxh3_64;

/// The bytes under one checksum. It is redb's page, so a page is read whole
/// and nothing more is.
const BLOCK: usize = 4096;
/// The bytes read at once when the storage is opened. A multiple of [`BLOCK`].
const STEP: usize = 1 << 20;

/// A storage that returns only the bytes that were in it when it was opened,
/// or were written through this since.
///
/// It takes 8 bytes of memory for each 4 KiB of the storage.
#[derive(Debug)]
pub struct Checked<B> {
    inner: B,
    /// Held for each read, and alone for each write, so a sum and its bytes
    /// are always seen together.
    known: RwLock<Known>,
}

/// Why a read failed that the storage answered with other bytes than it held.
#[derive(Debug, thiserror::Error)]
#[error("the file is damaged: the {len} bytes at {at} are not those written there")]
pub struct Changed {
    at: u64,
    len: usize,
}

#[derive(Debug)]
struct Known {
    len: u64,
    /// The checksum of each block. The last one can be shorter.
    sums: Vec<u64>,
}

fn overflow() -> Error {
    Error::other("an offset overflows")
}

fn size(bytes: usize) -> Result<u64, Error> {
    u64::try_from(bytes).map_err(|_| overflow())
}

fn index(offset: u64) -> Result<usize, Error> {
    usize::try_from(offset).map_err(|_| overflow())
}

fn end_of(offset: u64, bytes: usize) -> Result<u64, Error> {
    offset.checked_add(size(bytes)?).ok_or_else(overflow)
}

/// The start of the block that `offset` is in.
fn block_of(offset: u64) -> Result<u64, Error> {
    let block = size(BLOCK)?;
    Ok(offset.saturating_sub(offset.checked_rem(block).ok_or_else(overflow)?))
}

impl Known {
    /// The number of the block that starts at `offset`.
    fn number(offset: u64) -> Result<usize, Error> {
        index(offset.checked_div(size(BLOCK)?).ok_or_else(overflow)?)
    }

    /// The end of the last block that begins before `end`.
    fn whole(&self, end: u64) -> Result<u64, Error> {
        let start = block_of(end)?;
        Ok(if start == end {
            end
        } else {
            start.saturating_add(size(BLOCK)?).min(self.len)
        })
    }

    /// Reads whole blocks into `out`, from `start`, where one begins.
    fn read(&self, inner: &impl StorageBackend, start: u64, out: &mut [u8]) -> Result<(), Error> {
        inner.read(start, out)?;
        let first = Self::number(start)?;
        let sums = self.sums.get(first..).unwrap_or_default();
        for (at, block) in out.chunks(BLOCK).enumerate() {
            if sums.get(at) != Some(&xxh3_64(block)) {
                let at = start.saturating_add(size(at.saturating_mul(BLOCK))?);
                let len = block.len();
                return Err(Error::new(ErrorKind::InvalidData, Changed { at, len }));
            }
        }
        Ok(())
    }

    /// Reads the whole blocks around `start..end`, and gives where they begin.
    fn around(
        &self,
        inner: &impl StorageBackend,
        start: u64,
        end: u64,
    ) -> Result<(u64, Vec<u8>), Error> {
        let from = block_of(start)?;
        let to = self.whole(end)?;
        let mut bytes = vec![0; index(to.saturating_sub(from))?];
        self.read(inner, from, &mut bytes)?;
        Ok((from, bytes))
    }

    /// Notes that `bytes` are at `start`, where a block begins.
    fn note(&mut self, start: u64, bytes: &[u8]) -> Result<(), Error> {
        let first = Self::number(start)?;
        for (at, block) in bytes.chunks(BLOCK).enumerate() {
            let sum = xxh3_64(block);
            let at = first.saturating_add(at);
            match self.sums.get_mut(at) {
                Some(held) => *held = sum,
                None => self.sums.push(sum),
            }
        }
        Ok(())
    }

    /// What a longer storage gains reads as zero.
    fn set_len(&mut self, inner: &impl StorageBackend, len: u64) -> Result<(), Error> {
        // The block that the shorter end cuts is another one afterward.
        let cut = self.len.min(len);
        let (mut at, mut block) = self.around(inner, cut, cut)?;
        inner.set_len(len)?;
        self.sums.truncate(Self::number(at)?);
        self.len = len;
        block.truncate(index(cut.saturating_sub(at))?);
        while at < len {
            block.resize(BLOCK.min(index(len.saturating_sub(at))?), 0);
            self.sums.push(xxh3_64(&block));
            at = end_of(at, block.len())?;
            block.clear();
        }
        Ok(())
    }
}

impl<B: StorageBackend> Checked<B> {
    /// Reads all of `inner`, in order.
    ///
    /// # Errors
    ///
    /// Returns an error if it cannot be read.
    pub fn new(inner: B) -> Result<Self, Error> {
        let len = inner.len()?;
        let mut known = Known {
            len: 0,
            sums: Vec::new(),
        };
        let mut buffer = vec![0; STEP];
        while known.len < len {
            let left = usize::try_from(len.saturating_sub(known.len)).unwrap_or(usize::MAX);
            let part = buffer.get_mut(..left.min(STEP)).unwrap_or_default();
            inner.read(known.len, part)?;
            known.note(known.len, part)?;
            known.len = end_of(known.len, part.len())?;
        }
        Ok(Self {
            inner,
            known: RwLock::new(known),
        })
    }
}

impl<B: StorageBackend> StorageBackend for Checked<B> {
    /// The length it was given, so a file that lost its end does not read as a
    /// shorter one.
    fn len(&self) -> Result<u64, Error> {
        Ok(self
            .known
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let known = self.known.read().unwrap_or_else(PoisonError::into_inner);
        let end = end_of(offset, out.len())?;
        if end > known.len {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "read past the end of the storage",
            ));
        }
        if block_of(offset)? == offset && known.whole(end)? == end {
            return known.read(&self.inner, offset, out);
        }
        let (from, bytes) = known.around(&self.inner, offset, end)?;
        let skipped = index(offset.saturating_sub(from))?;
        let part = bytes
            .get(skipped..skipped.saturating_add(out.len()))
            .ok_or_else(overflow)?;
        out.copy_from_slice(part);
        drop(known);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), Error> {
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        known.set_len(&self.inner, len)
    }

    fn sync_data(&self) -> Result<(), Error> {
        self.inner.sync_data()
    }

    // NOTE(ts): a write that fails leaves the sums as they were. What it wrote
    // of its block is then refused until a later write has replaced it.
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        let end = end_of(offset, data.len())?;
        if end > known.len {
            known.set_len(&self.inner, end)?;
        }
        if block_of(offset)? == offset && known.whole(end)? == end {
            self.inner.write(offset, data)?;
            return known.note(offset, data);
        }
        let (from, mut bytes) = known.around(&self.inner, offset, end)?;
        let skipped = index(offset.saturating_sub(from))?;
        bytes
            .get_mut(skipped..skipped.saturating_add(data.len()))
            .ok_or_else(overflow)?
            .copy_from_slice(data);
        self.inner.write(offset, data)?;
        known.note(from, &bytes)
    }

    fn close(&self) -> Result<(), Error> {
        self.inner.close()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.inner.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.query_lock_range(start, end)
    }
}

// A test fails by panicking.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use redb::backends::InMemoryBackend;

    use super::*;

    fn draw(state: &mut u64, below: usize) -> usize {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(*state >> 33).unwrap() % below
    }

    /// Reads, writes and lengths that begin and end anywhere, beside the same
    /// ones on plain bytes.
    #[test]
    fn it_reads_as_the_storage_under_it_does() {
        let mut state = 5;
        let mut plain = vec![7; 10_000];
        let inner = InMemoryBackend::new();
        inner.set_len(10_000).unwrap();
        inner.write(0, &plain).unwrap();
        let mut checked = Checked::new(inner).unwrap();
        for step in 0..4000_u64 {
            let at = draw(&mut state, 5 * BLOCK);
            let len = match draw(&mut state, 3) {
                0 => BLOCK,
                1 => draw(&mut state, 400),
                _ => draw(&mut state, 3 * BLOCK),
            };
            let at = if len == BLOCK { at / BLOCK * BLOCK } else { at };
            match draw(&mut state, 8) {
                0 => {
                    checked.set_len(size(at).unwrap()).unwrap();
                    plain.resize(at, 0);
                }
                1..=3 if at + len <= plain.len() => {
                    let data = vec![u8::try_from(step % 251).unwrap(); len];
                    checked.write(size(at).unwrap(), &data).unwrap();
                    plain[at..at + len].copy_from_slice(&data);
                }
                4 => checked = Checked::new(checked.inner).unwrap(),
                _ => {
                    let mut out = vec![0; len];
                    let read = checked.read(size(at).unwrap(), &mut out);
                    assert_eq!(read.is_ok(), at + len <= plain.len(), "step {step}");
                    if read.is_ok() {
                        assert!(out == plain[at..at + len], "step {step}");
                    }
                }
            }
            assert_eq!(checked.len().unwrap(), size(plain.len()).unwrap());
        }
    }

    #[test]
    fn a_byte_that_changed_is_refused_until_its_block_is_written_again() {
        let inner = InMemoryBackend::new();
        inner.set_len(10_000).unwrap();
        let checked = Checked::new(inner).unwrap();
        for at in [0, 4095, 4096, 8191, 8192, 9999] {
            checked.inner.write(at, &[1]).unwrap();
            let start = block_of(at).unwrap();
            let len = BLOCK.min(index(10_000 - start).unwrap());
            let mut block = vec![0; len];
            // Any read or write of a part of the block meets it.
            for refused in [
                checked.read(start, &mut block),
                checked.read(start + 100, &mut [0; 10]),
                checked.write(start + 100, &[2; 10]),
            ] {
                assert_eq!(refused.unwrap_err().kind(), ErrorKind::InvalidData);
            }
            checked.write(start, &vec![3; len]).unwrap();
            checked.read(start, &mut block).unwrap();
            assert_eq!(block, vec![3; len]);
        }
        // The end is cut off, and the storage under it knows nothing of it.
        checked.inner.set_len(5000).unwrap();
        assert!(checked.read(8192, &mut [0; 10]).is_err());
    }
}
