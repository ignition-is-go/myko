//! A journal in one append-only file.
//!
//! This is the plain durable journal the store runs on until an indexed one
//! is behind the same trait. Each commit is one frame, written and flushed to
//! the disk before the commit returns. Every record is held in memory, so its
//! cost grows with the history. An indexed journal removes that.

use std::{
    fs::{File, OpenOptions},
    io::{BufReader, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
};

use myko_entry::{ChainId, EntryId, Sequence, Starts, stored};
use myko_journal::{Journal, JournalError, MemoryJournal, Record, Shelf};

const MAGIC: &[u8; 16] = b"myko/log-file/1\n";
const HASH_DOMAIN: &str = "myko/log-file-frame/1";
const FRAME_START: u8 = 1;
const FRAME_BATCH: u8 = 2;

/// A journal kept in one file. Two processes never open one file: the data
/// folder's lock is what holds a second one off.
pub struct LogFileJournal {
    path: PathBuf,
    file: File,
    starts: u32,
    index: MemoryJournal,
    /// Why this journal takes no more writes. After a failed write the end
    /// of the file is not known, and a commit written past it could be cut
    /// off with it at the next open.
    broken: Option<String>,
}

fn failed(path: &Path, what: &str, error: impl std::fmt::Display) -> JournalError {
    JournalError(format!("{what} {}: {error}", path.display()))
}

fn frame_hash(payload: &[u8]) -> [u8; 32] {
    *blake3::Hasher::new()
        .update(HASH_DOMAIN.as_bytes())
        .update(payload)
        .finalize()
        .as_bytes()
}

const fn shelf_tag(shelf: Shelf) -> u8 {
    match shelf {
        Shelf::Accepted => 1,
        Shelf::Quarantined => 2,
        Shelf::Held => 3,
    }
}

const fn shelf_of(tag: u8) -> Option<Shelf> {
    match tag {
        1 => Some(Shelf::Accepted),
        2 => Some(Shelf::Quarantined),
        3 => Some(Shelf::Held),
        _ => None,
    }
}

/// A cursor over one frame's payload.
struct Payload<'a>(&'a [u8]);

impl<'a> Payload<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn sized(&mut self) -> Option<&'a [u8]> {
        let size = u64::from_le_bytes(self.take(8)?.try_into().ok()?);
        self.take(usize::try_from(size).ok()?)
    }
}

/// Reads one frame's payload. `None` at the end of the file, and at a frame
/// that was not written whole.
fn read_frame(reader: &mut impl std::io::Read, left: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = [0_u8; 40];
    let Some(after_head) = left.checked_sub(40) else {
        return Ok(None);
    };
    reader.read_exact(&mut head)?;
    let Some((size, hash)) = head.split_first_chunk::<8>() else {
        return Ok(None);
    };
    let size = u64::from_le_bytes(*size);
    if size > after_head {
        return Ok(None);
    }
    let Ok(size) = usize::try_from(size) else {
        return Ok(None);
    };
    let mut payload = vec![0_u8; size];
    reader.read_exact(&mut payload)?;
    Ok((frame_hash(&payload) == *hash).then_some(payload))
}

impl LogFileJournal {
    /// Opens the journal at `path`, or makes an empty one there.
    ///
    /// The file holds what this journal committed, each commit under a hash
    /// and each entry beside its id. An entry is read back as the entry with
    /// that id, without checking again the signature that was checked before
    /// it was written.
    ///
    /// A frame at the end that was not written whole is a commit that never
    /// returned. It is cut off, and the cut is logged.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or is not this kind of
    /// journal, or if a whole frame in it does not read.
    pub fn open(path: &Path) -> Result<Self, JournalError> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)
            .map_err(|error| failed(path, "cannot open the journal", error))?;
        let size = file
            .metadata()
            .map_err(|error| failed(path, "cannot read the size of", error))?
            .len();
        let mut journal = Self {
            path: path.to_owned(),
            file: file
                .try_clone()
                .map_err(|error| failed(path, "cannot open the journal", error))?,
            starts: 0,
            index: MemoryJournal::new(),
            broken: None,
        };
        if size == 0 {
            journal.append(MAGIC)?;
            if let Some(folder) = path.parent() {
                File::open(folder)
                    .and_then(|folder| folder.sync_all())
                    .map_err(|error| failed(folder, "cannot flush the folder", error))?;
            }
            return Ok(journal);
        }

        file.seek(SeekFrom::Start(0))
            .map_err(|error| failed(path, "cannot read", error))?;
        let mut reader = BufReader::new(file);
        let mut magic = [0_u8; 16];
        let whole = size >= 16 && reader.read_exact(&mut magic).is_ok();
        if !whole || magic != *MAGIC {
            return Err(JournalError(format!(
                "{} is not a log file journal of this version",
                path.display()
            )));
        }
        let mut good: u64 = 16;
        while let Some(payload) = read_frame(&mut reader, size.saturating_sub(good))
            .map_err(|error| failed(path, "cannot read", error))?
        {
            journal.replay(&payload)?;
            let frame = u64::try_from(payload.len()).unwrap_or(u64::MAX);
            good = good.saturating_add(40).saturating_add(frame);
        }
        if good < size {
            tracing::warn!(
                path = %path.display(),
                kept_bytes = good,
                cut_bytes = size.saturating_sub(good),
                "the journal ends in a commit that was not written whole; it is cut off"
            );
            journal
                .file
                .set_len(good)
                .and_then(|()| journal.file.sync_all())
                .map_err(|error| failed(path, "cannot cut the unfinished end of", error))?;
        }
        Ok(journal)
    }

    fn replay(&mut self, payload: &[u8]) -> Result<(), JournalError> {
        let corrupt = |what: &str| {
            JournalError(format!(
                "{} holds a frame that passed its hash and does not read: {what}",
                self.path.display()
            ))
        };
        let mut payload = Payload(payload);
        match payload.byte() {
            Some(FRAME_START) => {
                self.starts = payload.u32().ok_or_else(|| corrupt("a start count"))?;
            }
            Some(FRAME_BATCH) => {
                let mut batch = Vec::new();
                while let Some(tag) = payload.byte() {
                    let onto = shelf_of(tag).ok_or_else(|| corrupt("a shelf"))?;
                    let id = payload
                        .sized()
                        .and_then(|id| std::str::from_utf8(id).ok())
                        .and_then(|id| EntryId::parse(id).ok())
                        .ok_or_else(|| corrupt("an entry id"))?;
                    let bytes = payload.sized().ok_or_else(|| corrupt("an entry"))?;
                    // The id is one this journal committed, in a frame whose
                    // hash held. The entry's signature was checked before it
                    // was written and is not checked again.
                    let durable = stored::read_own_committed(&id, bytes)
                        .map_err(|error| corrupt(&error.to_string()))?;
                    batch.push(Record::new(durable, onto));
                }
                self.index.commit(batch)?;
            }
            _ => return Err(corrupt("a frame kind")),
        }
        Ok(())
    }

    /// Writes `bytes` at the end of the file and flushes them to the disk.
    fn append(&mut self, bytes: &[u8]) -> Result<(), JournalError> {
        if let Some(broken) = &self.broken {
            return Err(JournalError(format!(
                "{} takes no more writes after one failed ({broken}). Restart the node.",
                self.path.display()
            )));
        }
        self.file
            .write_all(bytes)
            .and_then(|()| self.file.sync_data())
            .map_err(|error| {
                self.broken = Some(error.to_string());
                failed(&self.path, "cannot write", error)
            })
    }

    fn append_frame(&mut self, payload: &[u8]) -> Result<(), JournalError> {
        let size = u64::try_from(payload.len())
            .map_err(|_| JournalError("a commit is too large to frame".to_owned()))?;
        let mut frame = Vec::with_capacity(payload.len().saturating_add(40));
        frame.extend_from_slice(&size.to_le_bytes());
        frame.extend_from_slice(&frame_hash(payload));
        frame.extend_from_slice(payload);
        self.append(&frame)
    }
}

impl Journal for LogFileJournal {
    fn start(&mut self) -> Result<Starts, JournalError> {
        let starts = self
            .starts
            .checked_add(1)
            .ok_or_else(|| JournalError("the start count is used up".to_owned()))?;
        let mut payload = vec![FRAME_START];
        payload.extend_from_slice(&starts.to_le_bytes());
        self.append_frame(&payload)?;
        self.starts = starts;
        Ok(Starts(starts))
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        let mut payload = vec![FRAME_BATCH];
        for record in &batch {
            payload.push(shelf_tag(record.shelf));
            for bytes in [
                record.header().id().to_string().into_bytes(),
                record.durable().stored_bytes(),
            ] {
                let size = u64::try_from(bytes.len())
                    .map_err(|_| JournalError("an entry is too large to frame".to_owned()))?;
                payload.extend_from_slice(&size.to_le_bytes());
                payload.extend_from_slice(&bytes);
            }
        }
        self.append_frame(&payload)?;
        self.index.commit(batch)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.index.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.index.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.index.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.index.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.index.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.index.set_aside()
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn the_log_file_journal_keeps_the_journal_contract() -> Result<(), String> {
        let folder = crate::test_folder("log-file-contract")?;
        let path = folder.join("journal.log");
        let opened = LogFileJournal::open(&path).map_err(|error| error.to_string())?;
        let outcome = myko_journal::conformance(
            || opened,
            |journal| {
                drop(journal);
                LogFileJournal::open(&path)
                    .unwrap_or_else(|error| panic!("the journal did not reopen: {error}"))
            },
        );
        std::fs::remove_dir_all(&folder).map_err(|error| error.to_string())?;
        outcome
    }

    #[test]
    fn a_commit_that_was_not_written_whole_is_cut_off() -> Result<(), String> {
        let folder = crate::test_folder("log-file-torn")?;
        let path = folder.join("journal.log");
        let fail = |error: JournalError| error.to_string();
        let mut journal = LogFileJournal::open(&path).map_err(fail)?;
        assert_eq!(journal.start().map_err(fail)?, Starts(1));
        drop(journal);
        let whole = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
        let mut file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|e| e.to_string())?;
        file.write_all(&[9; 23]).map_err(|e| e.to_string())?;
        drop(file);

        let mut journal = LogFileJournal::open(&path).map_err(fail)?;
        assert_eq!(
            std::fs::metadata(&path).map_err(|e| e.to_string())?.len(),
            whole
        );
        assert_eq!(journal.start().map_err(fail)?, Starts(2));
        std::fs::remove_dir_all(&folder).map_err(|error| error.to_string())
    }
}
