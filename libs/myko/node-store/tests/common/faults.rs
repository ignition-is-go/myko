//! A redb journal whose disk hangs, or fails at random.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use myko_entry::{ChainId, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, Note, NoteEdit, Record};
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::{DataFolder, NodeStore, StoreOptions};

/// A small generator, so a run can be repeated from its seed.
pub struct Draws(AtomicU64);

impl Draws {
    pub const fn new(seed: u64) -> Self {
        Self(AtomicU64::new(seed))
    }

    pub fn below(&self, bound: u64) -> u64 {
        let mut z = self.0.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::SeqCst);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % bound
    }
}

/// What the disk does wrong. The test and the journal share it.
pub struct Faults {
    pub hang: AtomicBool,
    /// Reads hang too.
    pub hang_reads: AtomicBool,
    /// How long each commit takes at least, in milliseconds.
    pub delay: AtomicU64,
    /// Commits in 1,000 that fail before anything is written.
    pub commits: AtomicU64,
    /// Commits in 1,000 that fail after they landed.
    pub landed: AtomicU64,
    /// Reads in 100,000 that fail.
    pub reads: AtomicU64,
    /// Reopens in 1,000 that fail.
    pub reopens: AtomicU64,
    /// Everything that failed.
    pub failed: AtomicU64,
    draws: Draws,
}

impl Faults {
    pub fn new(seed: u64) -> Arc<Self> {
        Arc::new(Self {
            hang: AtomicBool::new(false),
            hang_reads: AtomicBool::new(false),
            delay: AtomicU64::new(0),
            commits: AtomicU64::new(0),
            landed: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            reopens: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            draws: Draws::new(seed),
        })
    }

    /// The disk works from now on.
    pub fn end(&self) {
        for rate in [&self.commits, &self.landed, &self.reads, &self.reopens] {
            rate.store(0, Ordering::SeqCst);
        }
    }

    fn strikes(&self, rate: &AtomicU64, of: u64) -> bool {
        let rate = rate.load(Ordering::SeqCst);
        let strikes = rate > 0 && self.draws.below(of) < rate;
        self.failed.fetch_add(u64::from(strikes), Ordering::SeqCst);
        strikes
    }
}

/// After one failure every call fails until the journal is opened again, as
/// redb does.
struct Faulty {
    inner: RedbJournal,
    faults: Arc<Faults>,
    latched: AtomicBool,
}

impl Faulty {
    fn open(file: &Path, faults: &Arc<Faults>) -> Result<Self, JournalError> {
        Ok(Self {
            inner: RedbJournal::open(file, Options::default())
                .map_err(|error| JournalError(error.to_string()))?,
            faults: Arc::clone(faults),
            latched: AtomicBool::new(false),
        })
    }

    fn check(&self, fails: bool, what: &str) -> Result<(), JournalError> {
        if fails {
            self.latched.store(true, Ordering::SeqCst);
        }
        if self.latched.load(Ordering::SeqCst) {
            return Err(JournalError(format!("a {what} failed")));
        }
        Ok(())
    }

    /// A hang can come before a commit reaches the disk, and after it.
    fn wait_for_the_disk(&self) {
        while self.faults.hang.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn read<T>(
        &self,
        call: impl FnOnce(&RedbJournal) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        while self.faults.hang_reads.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.check(self.faults.strikes(&self.faults.reads, 100_000), "read")?;
        call(&self.inner)
    }
}

impl Journal for Faulty {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.wait_for_the_disk();
        let began = Instant::now();
        self.check(self.faults.strikes(&self.faults.commits, 1000), "commit")?;
        self.inner.commit_noted(batch, notes)?;
        // What the real disk took is a part of it.
        let least = Duration::from_millis(self.faults.delay.load(Ordering::SeqCst));
        std::thread::sleep(least.saturating_sub(began.elapsed()));
        self.wait_for_the_disk();
        self.check(
            self.faults.strikes(&self.faults.landed, 1000),
            "commit that landed",
        )
    }

    fn reader(&self) -> Option<Self> {
        Some(Self {
            inner: self.inner.reader()?,
            faults: Arc::clone(&self.faults),
            latched: AtomicBool::new(false),
        })
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.read(Journal::notes)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.read(|journal| journal.entry(id))
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.read(|journal| journal.at(chain, number))
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.read(|journal| journal.top(chain))
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.read(Journal::chains)
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.read(Journal::forks)
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.read(Journal::set_aside)
    }
}

/// A store on the redb journal in `path`, whose disk does what `faults` says.
pub fn open(path: &Path, faults: &Arc<Faults>, options: StoreOptions) -> NodeStore {
    let folder = DataFolder::open(path).unwrap();
    let file = folder.journal_file();
    let journal = Faulty::open(&file, faults).unwrap();
    let faults = Arc::clone(faults);
    let reopen = move || {
        if faults.strikes(&faults.reopens, 1000) {
            return Err(JournalError("the reopen failed".to_owned()));
        }
        Faulty::open(&file, &faults)
    };
    NodeStore::start_reopening(folder, journal, options, Box::new(reopen)).unwrap()
}
