//! Storage that lets redb open a file without changing it.
//!
//! Opening a redb file can write to it: a repair after a crash rewrites the
//! header, and so does a plain open of some files. A journal must leave a file
//! it refuses exactly as it found it, so it first opens the file through a
//! [`Probe`]. Every write lands in memory over the file, and reads see those
//! writes. Locks go to the real storage, so the probe still refuses a file
//! another handle holds.

use std::{
    collections::BTreeMap,
    ops::Bound,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use redb::{BackendError, StorageBackend};

type BackendIoError = std::io::Error;

/// The unit the probe copies on its first write to a part of the file. Any
/// size works; this one matches redb's default page.
const BLOCK: u64 = 4096;

fn block_len() -> usize {
    usize::try_from(BLOCK).unwrap_or(usize::MAX)
}

#[derive(Debug)]
struct Overlay {
    /// The storage length as redb has set it.
    len: u64,
    /// Bytes of the real storage at or past this offset read as zero, because
    /// redb shrank the storage below it at some point.
    floor: u64,
    blocks: BTreeMap<u64, Box<[u8]>>,
}

/// Real storage behind a write overlay held in memory.
#[derive(Debug)]
pub struct Probe<B> {
    inner: Arc<B>,
    overlay: Mutex<Overlay>,
}

fn other(message: &str) -> BackendIoError {
    std::io::Error::other(message.to_owned())
}

impl<B: StorageBackend> Probe<B> {
    pub fn new(inner: Arc<B>) -> Result<Self, BackendIoError> {
        let len = inner.len()?;
        Ok(Self {
            inner,
            overlay: Mutex::new(Overlay {
                len,
                floor: len,
                blocks: BTreeMap::new(),
            }),
        })
    }

    fn overlay(&self) -> MutexGuard<'_, Overlay> {
        self.overlay.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The real bytes of block `index`, with zeros past the floor.
    fn base_block(&self, overlay: &Overlay, index: u64) -> Result<Box<[u8]>, BackendIoError> {
        let mut block = vec![0; block_len()].into_boxed_slice();
        let start = index
            .checked_mul(BLOCK)
            .ok_or_else(|| other("offset overflow"))?;
        let end = overlay.floor.min(start.saturating_add(BLOCK));
        if end > start {
            let take =
                usize::try_from(end.saturating_sub(start)).map_err(|_| other("block too large"))?;
            let out = block.get_mut(..take).ok_or_else(|| other("block bounds"))?;
            self.inner.read(start, out)?;
        }
        Ok(block)
    }

    /// Calls `each` with every block that `offset..offset + len` touches: its
    /// index, the range inside the block, and the range inside the caller's
    /// buffer.
    fn spans(
        offset: u64,
        len: usize,
        mut each: impl FnMut(
            u64,
            std::ops::Range<usize>,
            std::ops::Range<usize>,
        ) -> Result<(), BackendIoError>,
    ) -> Result<(), BackendIoError> {
        let mut done = 0_usize;
        while done < len {
            let at = offset
                .checked_add(u64::try_from(done).map_err(|_| other("length overflow"))?)
                .ok_or_else(|| other("offset overflow"))?;
            let index = at / BLOCK;
            let inside = usize::try_from(at % BLOCK).map_err(|_| other("offset overflow"))?;
            let take = block_len()
                .saturating_sub(inside)
                .min(len.saturating_sub(done));
            let inside_end = inside.saturating_add(take);
            let done_end = done.saturating_add(take);
            each(index, inside..inside_end, done..done_end)?;
            done = done_end;
        }
        Ok(())
    }
}

impl<B: StorageBackend> StorageBackend for Probe<B> {
    fn len(&self) -> Result<u64, BackendIoError> {
        Ok(self.overlay().len)
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "the overlay must stay locked for the whole call"
    )]
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendIoError> {
        let overlay = self.overlay();
        let end = offset
            .checked_add(u64::try_from(out.len()).map_err(|_| other("length overflow"))?)
            .ok_or_else(|| other("offset overflow"))?;
        if end > overlay.len {
            return Err(BackendIoError::new(
                std::io::ErrorKind::UnexpectedEof,
                "read past the end of the storage",
            ));
        }
        Self::spans(offset, out.len(), |index, inside, outside| {
            let base;
            let block = if let Some(block) = overlay.blocks.get(&index) {
                block
            } else {
                base = self.base_block(&overlay, index)?;
                &base
            };
            let from = block.get(inside).ok_or_else(|| other("block bounds"))?;
            out.get_mut(outside)
                .ok_or_else(|| other("buffer bounds"))?
                .copy_from_slice(from);
            Ok(())
        })
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "the overlay must stay locked for the whole call"
    )]
    fn set_len(&self, len: u64) -> Result<(), BackendIoError> {
        let mut overlay = self.overlay();
        if len < overlay.len {
            overlay.floor = overlay.floor.min(len);
            // Bytes past the new end must read as zero if the storage grows
            // again, so clear them in the blocks the overlay holds.
            let first = len / BLOCK;
            let cut = usize::try_from(len % BLOCK).map_err(|_| other("offset overflow"))?;
            overlay.blocks.retain(|&index, _| index <= first);
            if let Some(block) = overlay.blocks.get_mut(&first) {
                block
                    .get_mut(cut..)
                    .into_iter()
                    .flatten()
                    .for_each(|byte| *byte = 0);
            }
        }
        overlay.len = len;
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendIoError> {
        Ok(())
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "the overlay must stay locked for the whole call"
    )]
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendIoError> {
        let mut overlay = self.overlay();
        Self::spans(offset, data.len(), |index, inside, outside| {
            if !overlay.blocks.contains_key(&index) {
                let block = self.base_block(&overlay, index)?;
                overlay.blocks.insert(index, block);
            }
            let block = overlay
                .blocks
                .get_mut(&index)
                .ok_or_else(|| other("a block just stored is missing"))?;
            block
                .get_mut(inside)
                .ok_or_else(|| other("block bounds"))?
                .copy_from_slice(data.get(outside).ok_or_else(|| other("buffer bounds"))?);
            Ok(())
        })?;
        let end = offset
            .checked_add(u64::try_from(data.len()).map_err(|_| other("length overflow"))?)
            .ok_or_else(|| other("offset overflow"))?;
        overlay.len = overlay.len.max(end);
        Ok(())
    }

    fn close(&self) -> Result<(), BackendIoError> {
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

/// Shared storage, so the probe and then the journal can open one backend in
/// turn. Every call goes straight through.
#[derive(Debug)]
pub struct Shared<B>(pub Arc<B>);

impl<B: StorageBackend> StorageBackend for Shared<B> {
    fn len(&self) -> Result<u64, BackendIoError> {
        self.0.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendIoError> {
        self.0.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendIoError> {
        self.0.set_len(len)
    }

    fn sync_data(&self) -> Result<(), BackendIoError> {
        self.0.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendIoError> {
        self.0.write(offset, data)
    }

    fn close(&self) -> Result<(), BackendIoError> {
        self.0.close()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.0.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.0.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.0.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.0.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.0.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.0.query_lock_range(start, end)
    }
}
