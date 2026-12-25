# myko-journal-redb

A `Journal` on disk, kept in one redb file. Every `commit` and `start` is one
redb write transaction with immediate durability, two-phase commit and quick
repair. A batch is in the file whole when `commit` returns, or none of it is.

## What is protected

- **A process killed at any point.** Nothing reported as committed is lost or
  changed, and no part of an unreported batch shows in any index. The `kill`
  tests prove this by killing a committing child with SIGKILL, mostly inside a
  commit, and comparing every stored entry byte for byte afterward.
- **A process killed while it makes a new journal.** The journal is made whole
  under a temporary name in the same folder (`.<name>.creating`), flushed,
  linked into place and the folder flushed. A file at the journal's path is
  always a complete journal. A temporary file a killed creation left is removed
  at the next open. `kill_during_creation` tests this.
- **One process at a time.** `open` takes an exclusive lock (`flock` on
  Unix, through `std::fs::File::try_lock`) on a lock file beside the journal,
  `.<name>.lock`, before it does anything else, and holds it until the journal
  is dropped. Cleanup of a stale temporary file, creation and the link all
  happen under it. A second opener gets `OpenError::Locked` ("the journal is
  in use") and changes nothing: it deletes, links and repairs nothing. The
  operating system releases the lock when its holder dies, so a crash leaves
  nothing to clean up by hand. The lock file is never removed; it holds no
  data. `two_processes_create_at_once` starts two openers at once and kills
  them at random moments.
- **A file system without working locks is refused.** If the lock call fails
  for any reason other than another holder, `open` refuses with
  `OpenError::Storage` and opens nothing. There is no fallback. A network file
  system whose locks are not enforced across machines does not protect a
  journal opened from two machines (inferred, not tested).
- **A standing that disagrees is refused.** A record's standing is kept twice,
  in its shelf byte and in the `set_aside` index. Every read checks both, in
  both directions, and refuses with an error that says "standing disagrees".
  Every single-bit flip of the shelf byte is either a disagreement or a byte
  that names no shelf (read from code; `a_flipped_shelf_byte_is_refused_not_served`
  flips both low bits on all three shelves). One source of truth would turn a
  single flipped bit into a silent change of standing; two that must agree
  turn it into a refusal.
- **A file the journal refuses is not changed.** Opening first reads the file
  through an overlay that keeps every write redb makes in memory. A damaged
  file, a foreign redb file, an unknown layout, an empty, truncated or text
  file is refused byte for byte unchanged (`refusals` and `flips` tests).
- **A damaged file is refused at open.** `open` checks the checksum of every
  page redb can reach before it trusts any of them, and refuses with
  `OpenError::Damaged` ("the journal file is damaged and was not changed"). It
  never repairs or truncates one. A repair would drop entries without a word,
  and the node above would sign their numbers again, because it takes its next
  number from the top of its chain here. See "The check at open".
- **The newer of two commits is opened.** redb writes a commit beside the last
  one and then flips one bit to switch to it. No checksum covers that bit. If
  the file names the older commit and the newer one is whole, `open` takes the
  newer. After a kill between the two writes this keeps a whole commit that was
  not reported. After damage to the bit it keeps one that was. `open` writes
  the whole file over itself and flushes it before it checks that commit and
  writes the bit, and flushes the bit before the journal is used. If a flush
  fails it refuses with `OpenError::NotDurable`, and when the first one fails
  the bit is not touched. An open that finds no newer commit writes nothing
  again.
- **A flush that failed once.** After a failed flush Linux can count the lost
  pages as written, so a later flush reports success without them, and they are
  gone once the cache is (inferred, not tested on a real disk). `open` can find
  the commit of that flush whole in the cache. Because it writes the file again
  first, a commit it takes is on the disk. `lost_flush` simulates such a
  kernel. In 245 runs 70 took the commit and none lost it. Without the second
  writing, 35 of the 245 went wrong (measured).
- **A power loss in the open that follows a kill.** `power` simulates a disk
  that keeps what was flushed and any part of the rest, in any order. It stops
  a process at every step of its commits, then cuts the power at every step of
  the next open. In 30,016 such double crashes every journal opened with every
  reported batch whole (measured). Without the first flush, 280 of 30,004 did
  not (measured).
- **A header this build does not know is refused.** The crate reads redb's
  header by offset to find the newer commit. A header that is not laid out as
  redb 4.6.0 lays it out gets `OpenError::UnknownHeader`. The crate depends on
  exactly that release, and the tests fail if another moves the fields.
- **A write that failed is not forgotten.** A commit that returns an error can
  be in the file whole, and the next open finds it (3 of the 16 steps at which
  `failed_commit` makes one fail, measured). redb would go on answering reads
  from its cache with the top from before the commit, and a node would sign
  that number again. So after a write that redb could not finish, every call
  refuses until the journal is opened again. A node opened on it then
  continues after the failed entry if that is stored. If it is not stored, the
  number is free, so an entry must not leave the process before its commit
  returned Ok.
- **Damage that comes while the journal is open is an error, not an answer.**
  redb checks no page checksum on an ordinary read (read from redb 4.6.0
  source). So the journal keeps a checksum of every 4 KiB of the file in memory,
  taken as it opens and at each write, and checks what the disk returns against
  it. A read that does not match fails with "the file is damaged", and every
  later call refuses until the journal is opened again. That open checks the
  whole file and names the damage. `Checked` is that storage, for other redb
  files too.
- **A stored record is checked against its id.** Every read rebuilds the entry
  with `myko_entry::stored::read_own_committed`, which checks that the header
  hashes to the entry id the record is stored under and that the content matches
  the header.

## Memory

The checksums take 8 bytes for each 4 KiB of the file, so 2 MiB for a journal of
1 GiB. No setting turns them off.

The page cache holds at most 64 MiB. `Options::cache_size` sets another size,
and so does the environment variable `MYKO_JOURNAL_CACHE_BYTES`. A value that
is not a number is refused. redb's own default is 1 GiB, and a journal that
large fills it and keeps it for as long as it is open.

Measured on a journal of 1.14 GB and 600,008 entries, in a release build, on
an NVMe disk with ext4, with the file in the kernel's cache, as the range of
three rounds:

| Cache | Reads of any entry | Reads among 2% | Commits of 1 | Commits of 100 | Peak memory |
| --- | --- | --- | --- | --- | --- |
| 16 MiB | 83,000 to 97,000/s | 116,000 to 145,000/s | 1,396 to 1,515/s | 243 to 305/s | 59 MB |
| 64 MiB | 97,000 to 106,000/s | 143,000 to 166,000/s | 1,260 to 1,455/s | 198 to 227/s | 110 MB |
| 256 MiB | 89,000 to 107,000/s | 156,000 to 172,000/s | 1,425 to 1,484/s | 232 to 269/s | 307 MB |
| 1 GiB | 118,000 to 137,000/s | 148,000 to 172,000/s | 1,398 to 1,606/s | 221 to 280/s | 1,101 MB |

Other work ran on the machine, and the commit rates of one size differ between
rounds by as much as the sizes do.

The check at open takes at most 16 MiB of cache. That file opened with a peak
of 21 MB, and opened and answered a read of every entry in a control group
limited to 128 MB. `memory` repeats this.

## The check at open

The check reads the whole file at every open, so the time grows with the file.
Measured in a release build on an NVMe disk with ext4, where cold means the
file was dropped from the kernel's cache first:

| File | Entries | Cold | Warm |
| --- | --- | --- | --- |
| 39 MB | 18,008 | 0.05 to 0.13 s | 0.02 s |
| 329 MB | 180,008 | 0.43 to 0.48 s | 0.21 to 0.24 s |
| 1.26 GB | 700,008 | 2.2 to 2.4 s | 1.3 to 1.4 s |
| 2.28 GB | 836,008 | 3.0 to 3.1 s | 1.9 to 2.2 s |

An open that takes the newer of two commits checks twice and writes the file
again. With the 1.26 GB file warm that took 2.4 s, and a plain open 1.2 s
(measured).

`open_cost` in `tests/write_rate.rs` repeats the measurement.

`open` first reads the file once in order. Without that, the check reads cold
pages one at a time and took 3.2 s on a 286 MB file (measured).

The check has no setting that turns it off. A cheaper guard compares each
chain's top at open with a copy kept elsewhere. It takes about a millisecond,
and with a copy that was itself never damaged it stopped every reused number.
It still let 11 of 18,293 flips end the process, because redb goes on to read
damaged pages and can panic twice inside a drop (measured). What would make the check cheaper is one pass
over the pages where redb makes several, or checking pages on several threads.
Both belong in redb.

In 157,848 single-bit flips of a journal of 312 entries (measured, release
build), `open` refused 131,508 and changed none of those files. The other
26,340 did no harm: every read, a commit of 200 more entries and a reopen gave
the right answers. No flip hid a chain's top, gave a wrong answer or ended the
process. 154,848 of the flips were aimed at the header, the index keys and the
start of each page, and 3,000 were random. Half of each hit a closed file, and
half hit a file as a killed process leaves it. `flips` runs a sample of them.

## What is not protected

- **A node needs a writable data folder.** `open` makes the lock file, the
  temporary file and a new journal there, and removes a stale temporary file.
  In a read-only folder it refuses unless the lock file is already there and
  nothing needs to be removed.
- **Damage after the file is open that nobody reads.** It shows when the page is
  read, or at the next open.
- **redb can panic on a damaged page.** No damage of a file does that once it is
  open, because the damaged page does not reach redb. The check at open reads
  damaged pages. Every journal call and the open catch a panic and return an
  error. After that the journal refuses every later call, because redb's state
  after a panic is not trusted. The panic message still reaches the process's
  panic hook. A panic inside a drop during another panic cannot be caught and
  ends the process, and so does any panic in a build with `panic = "abort"` or
  on wasm32.
- **An older copy of the whole file.** A journal restored from a backup is
  undamaged, and a node that opens it signs used numbers again.
- **Damage in several places at once.** The tests flip one bit at a time.
  Damage that also clears redb's two-phase flag, or that hits both the flag
  that picks the commit and the newer commit itself, can open the older commit
  (read from redb 4.6.0 source).
- **A disk that lies about flush.** A disk or virtual disk that acknowledges a
  flush it did not make can lose committed data on power loss. The tests kill
  real processes, and cut the power of a simulated disk only.
- **Turning off quick repair is not something the tests detect.** It decides
  how much of the file the next open of a killed journal walks. Keep it on.
  With two-phase commit off too, `a_stop_after_any_write_opens` and `power`
  fail.
