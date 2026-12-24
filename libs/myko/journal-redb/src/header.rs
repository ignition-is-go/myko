//! What this crate knows of redb's header, and the check that a file has it.
//!
//! redb gives no way to ask which of its two commits is newer, so the crate
//! reads the header itself. Everything here was read from redb 4.6.0, file
//! format 3. A header that differs in anything read here is refused, because a
//! guess could open an older commit and let its numbers be used again.

use redb::StorageBackend;

use crate::{OpenError, open_failed};

const MAGIC: &[u8] = b"redb\x1a\x0a\xa9\x0d\x0a";
/// The byte that holds redb's flags.
pub const FLAGS_AT: u64 = 9;
/// Set when the second slot holds the commit to open.
const PRIMARY_BIT: u8 = 1;
/// The primary bit, "recovery required" and "two-phase commit". Another bit is
/// one redb sets only for several processes on one file, or does not know.
const KNOWN_FLAGS: u8 = 0b111;
const PAGE_SIZE_AT: usize = 12;
const PAGE_SIZE: u32 = 4096;
const SLOTS_AT: [usize; 2] = [64, 192];
/// The file format, which is the first byte of each commit slot.
const FILE_FORMAT: u8 = 3;
/// Where a slot keeps the id of its transaction, counted from the slot.
const TRANSACTION_ID_AT: usize = 104;
/// The parts of a slot that redb 4.6.0 always writes as zero.
const ZERO_IN_SLOT: [std::ops::Range<usize>; 2] = [3..8, 72..104];
const LENGTH: usize = 320;

/// The parts of the header that say which commit is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    flags: u8,
    transactions: [u64; 2],
}

fn array<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..)?.first_chunk().copied()
}

impl Header {
    /// Reads the header, and refuses one that is not laid out as this crate
    /// knows it.
    pub fn read(backend: &impl StorageBackend) -> Result<Self, OpenError> {
        let mut bytes = [0; LENGTH];
        if backend.len().map_err(open_failed)? < 2 * u64::from(PAGE_SIZE) {
            return Err(OpenError::UnknownHeader("it is too short"));
        }
        backend.read(0, &mut bytes).map_err(open_failed)?;
        Self::parse(&bytes).map_err(OpenError::UnknownHeader)
    }

    fn parse(bytes: &[u8; LENGTH]) -> Result<Self, &'static str> {
        const SHORT: &str = "it is too short";
        if !bytes.starts_with(MAGIC) {
            return Err("it does not start as a redb file does");
        }
        let [flags, padding @ ..] = array::<3>(bytes, MAGIC.len()).ok_or(SHORT)?;
        if flags & !KNOWN_FLAGS != 0 {
            return Err("it sets a flag this build does not know");
        }
        if padding != [0; 2] {
            return Err("its padding is not zero");
        }
        if array(bytes, PAGE_SIZE_AT).map(u32::from_le_bytes) != Some(PAGE_SIZE) {
            return Err("its page size is not 4096");
        }
        let mut transactions = [0; 2];
        for (transaction, at) in transactions.iter_mut().zip(SLOTS_AT) {
            let slot = bytes.get(at..).ok_or(SHORT)?;
            if slot.first() != Some(&FILE_FORMAT) {
                return Err("a commit slot does not name file format 3");
            }
            for range in ZERO_IN_SLOT {
                if slot.get(range).ok_or(SHORT)?.iter().any(|&byte| byte != 0) {
                    return Err("a commit slot uses bytes that are always zero");
                }
            }
            *transaction = array(slot, TRANSACTION_ID_AT)
                .map(u64::from_le_bytes)
                .ok_or(SHORT)?;
        }
        Ok(Self {
            flags,
            transactions,
        })
    }

    /// The flags that open the newer of redb's two commits, when the stored
    /// flags open the older. `None` when the stored flags are right.
    ///
    /// redb writes a commit into the spare slot, flushes, and then flips the
    /// primary bit. A kill between the two leaves a newer commit in the spare
    /// slot that was never reported. One flipped bit in the file of a killed
    /// process looks the same, but there the newer commit was reported, and
    /// opening the older one would hide it and let its numbers be used again.
    /// The two cannot be told apart, so the newer commit is taken in both, if
    /// it is whole.
    pub const fn flags_of_a_newer_spare(self) -> Option<u8> {
        let [first, second] = self.transactions;
        let spare_is_newer = if self.flags & PRIMARY_BIT == 0 {
            second > first
        } else {
            first > second
        };
        if spare_is_newer {
            Some(self.flags ^ PRIMARY_BIT)
        } else {
            None
        }
    }
}

// A test fails by panicking.
#[cfg(test)]
#[allow(
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use redb::{Builder, Database, ReadableDatabase, TableDefinition};

    use super::*;

    const COUNT: TableDefinition<(), u64> = TableDefinition::new("count");

    #[derive(Debug, Clone, Default)]
    struct Bytes(Arc<Mutex<Vec<u8>>>);

    impl Bytes {
        fn with<T>(&self, call: impl FnOnce(&mut Vec<u8>) -> T) -> T {
            call(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
        }

        fn header(&self) -> [u8; LENGTH] {
            self.with(|bytes| array(bytes, 0)).unwrap_or([0; LENGTH])
        }
    }

    fn at(offset: u64) -> usize {
        usize::try_from(offset).unwrap_or(usize::MAX)
    }

    impl StorageBackend for Bytes {
        fn len(&self) -> Result<u64, std::io::Error> {
            Ok(self.with(|bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX)))
        }
        fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), std::io::Error> {
            self.with(|bytes| out.copy_from_slice(&bytes[at(offset)..at(offset) + out.len()]));
            Ok(())
        }
        fn set_len(&self, len: u64) -> Result<(), std::io::Error> {
            self.with(|bytes| bytes.resize(at(len), 0));
            Ok(())
        }
        fn sync_data(&self) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn write(&self, offset: u64, data: &[u8]) -> Result<(), std::io::Error> {
            self.with(|bytes| bytes[at(offset)..at(offset) + data.len()].copy_from_slice(data));
            Ok(())
        }
    }

    fn open(bytes: &Bytes) -> Database {
        Builder::new()
            .create_with_backend(bytes.clone())
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn put(db: &Database, value: u64) -> Result<(), redb::Error> {
        let mut txn = db.begin_write()?;
        txn.set_two_phase_commit(true);
        txn.set_quick_repair(true);
        txn.open_table(COUNT)?.insert((), value)?;
        txn.commit()?;
        Ok(())
    }

    fn get(db: &Database) -> Result<u64, redb::Error> {
        let value = db.begin_read()?.open_table(COUNT)?.get(())?;
        Ok(value.map_or(0, |value| value.value()))
    }

    /// Every commit of the linked redb moves the primary bit and the ids as
    /// this module reads them, and the primary bit alone picks the commit redb
    /// opens. A redb that changes any of it fails here.
    #[test]
    fn redb_keeps_its_header_as_this_crate_reads_it() {
        let bytes = Bytes::default();
        let db = open(&bytes);
        let parse = |bytes: &[u8; LENGTH]| Header::parse(bytes).unwrap_or_else(|e| panic!("{e}"));
        put(&db, 0).unwrap_or_else(|error| panic!("{error}"));
        let mut last = parse(&bytes.header());
        for value in 1..=5 {
            put(&db, value).unwrap_or_else(|error| panic!("{error}"));
            let now = parse(&bytes.header());
            let primary = usize::from(now.flags & PRIMARY_BIT);
            assert_ne!(
                now.flags & PRIMARY_BIT,
                last.flags & PRIMARY_BIT,
                "a commit did not flip the primary bit"
            );
            assert!(
                now.transactions[primary] > last.transactions[primary ^ 1],
                "the primary slot does not hold the newer id"
            );
            assert_eq!(
                now.transactions[primary ^ 1],
                last.transactions[primary ^ 1],
                "a commit changed the slot before it"
            );
            assert_eq!(now.flags_of_a_newer_spare(), None);

            // The same bytes with the bit flipped back name the commit before,
            // which redb then opens, and which this crate knows is older.
            let older = Bytes(Arc::new(Mutex::new(bytes.with(|bytes| bytes.clone()))));
            older.with(|bytes| bytes[at(FLAGS_AT)] ^= PRIMARY_BIT);
            assert_eq!(
                parse(&older.header()).flags_of_a_newer_spare(),
                Some(now.flags)
            );
            assert_eq!(get(&open(&older)).ok(), Some(value - 1));
            last = now;
        }
        drop(db);
        assert_eq!(parse(&bytes.header()).flags_of_a_newer_spare(), None);
    }

    /// A header that differs in anything this crate reads is refused.
    #[test]
    fn a_header_this_crate_does_not_know_is_refused() {
        let bytes = Bytes::default();
        put(&open(&bytes), 1).unwrap_or_else(|error| panic!("{error}"));
        let good = bytes.header();
        assert!(Header::parse(&good).is_ok());
        for (at, value) in [
            (0, b'R'),
            (9, 0b1000 | good[9]),
            (10, 1),
            (12, 1),
            (64, 4),
            (192, 4),
            (67, 1),
            (64 + 72, 1),
            (192 + 103, 1),
        ] {
            let mut other = good;
            other[at] = value;
            assert!(Header::parse(&other).is_err(), "byte {at} as {value}");
        }
    }

    /// A file that ends inside the first two pages is refused before its
    /// header is read. redb never makes one that short.
    #[test]
    fn a_header_that_is_too_short_is_refused() {
        let bytes = Bytes::default();
        put(&open(&bytes), 1).unwrap_or_else(|error| panic!("{error}"));
        for len in [0, 9, LENGTH - 1, LENGTH, 4096, 8191] {
            let short = Bytes(Arc::new(Mutex::new(bytes.with(|b| b[..len].to_vec()))));
            assert!(
                matches!(Header::read(&short), Err(OpenError::UnknownHeader(_))),
                "{len} bytes"
            );
        }
        let least = Bytes(Arc::new(Mutex::new(bytes.with(|b| b[..8192].to_vec()))));
        assert!(Header::read(&least).is_ok());
    }
}
