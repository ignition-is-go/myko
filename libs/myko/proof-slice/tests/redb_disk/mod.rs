//! A redb journal on storage that forgets, at a stop, what was not synced.

use std::{
    cell::Cell,
    io::Error,
    sync::{Arc, Mutex, PoisonError},
};

use myko_entry::{ChainId, EntryId, Sequence, Starts};
use myko_journal::{Failure, Journal, JournalError, Note, Record};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};
use myko_proof_slice::{Disk, Outcome};

/// The bytes now, and what undoes each write since the last sync.
#[derive(Debug, Default)]
struct Bytes {
    now: Vec<u8>,
    undo: Vec<Undo>,
    fails: bool,
}

#[derive(Debug)]
enum Undo {
    Write(usize, Vec<u8>),
    /// The bytes after this length were cut off or were not there yet.
    Length(usize, Vec<u8>),
}

#[derive(Debug, Clone, Default)]
struct Storage(Arc<Mutex<Bytes>>);

impl Storage {
    fn with<T>(&self, act: impl FnOnce(&mut Bytes) -> T) -> T {
        act(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// What is there after a power cut now.
    fn synced(&self) -> Vec<u8> {
        self.with(|bytes| {
            let mut then = bytes.now.clone();
            for undo in bytes.undo.iter().rev() {
                match undo {
                    Undo::Write(from, old) => then[*from..from + old.len()].copy_from_slice(old),
                    Undo::Length(length, cut) => {
                        then.truncate(*length);
                        then.extend_from_slice(cut);
                    }
                }
            }
            then
        })
    }
}

fn index(value: u64) -> Result<usize, Error> {
    usize::try_from(value).map_err(Error::other)
}

fn failed() -> Error {
    Error::other("the disk failed")
}

impl StorageBackend for Storage {
    fn len(&self) -> Result<u64, Error> {
        u64::try_from(self.with(|bytes| bytes.now.len())).map_err(Error::other)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let from = index(offset)?;
        self.with(|bytes| {
            let there = bytes.now.get(from..from + out.len());
            out.copy_from_slice(there.ok_or_else(|| Error::other("read past the end"))?);
            Ok(())
        })
    }

    fn set_len(&self, len: u64) -> Result<(), Error> {
        let len = index(len)?;
        self.with(|bytes| {
            if bytes.fails {
                return Err(failed());
            }
            let kept = len.min(bytes.now.len());
            let cut = bytes.now[kept..].to_vec();
            bytes.undo.push(Undo::Length(kept, cut));
            bytes.now.resize(len, 0);
            Ok(())
        })
    }

    fn sync_data(&self) -> Result<(), Error> {
        self.with(|bytes| {
            if bytes.fails {
                return Err(failed());
            }
            bytes.undo.clear();
            Ok(())
        })
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let from = index(offset)?;
        self.with(|bytes| {
            if bytes.fails {
                return Err(failed());
            }
            let there = bytes.now.get_mut(from..from + data.len());
            let there = there.ok_or_else(|| Error::other("write past the end"))?;
            let old = there.to_vec();
            there.copy_from_slice(data);
            bytes.undo.push(Undo::Write(from, old));
            Ok(())
        })
    }
}

pub struct RedbDisk {
    journal: RedbJournal,
    storage: Storage,
    failing: Cell<Option<Failure>>,
}

impl RedbDisk {
    fn on(now: Vec<u8>) -> Outcome<Self> {
        let storage = Storage(Arc::new(Mutex::new(Bytes {
            now,
            ..Bytes::default()
        })));
        let options = Options {
            cache_size: Some(1 << 20),
        };
        Ok(Self {
            journal: RedbJournal::open_backend(storage.clone(), options)?,
            storage,
            failing: Cell::new(None),
        })
    }
}

impl Disk for RedbDisk {
    fn blank() -> Outcome<Self> {
        Self::on(Vec::new())
    }

    fn again(&self) -> Outcome<Self> {
        Self::on(self.storage.synced())
    }

    fn everything(&self) -> Outcome<Vec<Record>> {
        let mut records = Vec::new();
        for chain in self.journal.chains()? {
            let mut number = Some(Sequence::FIRST);
            let top = self.journal.top(&chain)?;
            while let Some(at) = number.filter(|at| Some(*at) <= top) {
                records.extend(self.journal.at(&chain, at)?);
                number = at.next();
            }
        }
        Ok(records)
    }

    fn fail_next(&self, failure: Option<Failure>) {
        self.failing.set(failure);
    }
}

impl Journal for RedbDisk {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.journal.start()
    }

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        let failure = self.failing.take();
        if failure == Some(Failure::Nothing) {
            // The storage refuses the first write, and all after it.
            self.storage.with(|bytes| bytes.fails = true);
        }
        self.journal.commit_noted(batch, notes)?;
        match failure {
            Some(_) => Err(JournalError("the disk failed".to_owned())),
            None => Ok(()),
        }
    }

    fn note(&self, name: &[u8]) -> Result<Option<Vec<u8>>, JournalError> {
        self.journal.note(name)
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.journal.notes()
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.journal.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.journal.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.journal.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.journal.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.journal.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.journal.set_aside()
    }
}
