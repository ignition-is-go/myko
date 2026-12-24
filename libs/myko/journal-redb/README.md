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
  not reported. After damage to the bit it keeps one that was.
- **A stored record damaged while the journal is open is refused, not
  served.** Every read rebuilds the entry with `myko_entry::stored::read_own_committed`, which
  checks that the header hashes to the entry id the record is stored under and
  that the content matches the header. The rest of the journal still answers.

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
build), `open` refused 130,874 and changed none of those files. The other
26,974 did no harm: every read, a commit of 200 more entries and a reopen gave
the right answers. No flip hid a chain's top, gave a wrong answer or ended the
process. 154,848 of the flips were aimed at the header, the index keys and the
start of each page, and 3,000 were random. Half of each hit a closed file, and
half hit a file as a killed process leaves it. `flips` runs a sample of them.

## What is not protected

- **A node needs a writable data folder.** `open` makes the lock file, the
  temporary file and a new journal there, and removes a stale temporary file.
  In a read-only folder it refuses unless the lock file is already there and
  nothing needs to be removed.
- **Damage after the file is open.** The check runs at open only, and redb's
  ordinary reads check no page checksum (read from redb 4.6.0 source). Damage
  to a record's bytes or its standing is still refused on the read. Damage to
  an index page that redb then reads from disk can make a call fail, miss an
  entry, or hide a chain's top. The next open refuses the file, unless a commit
  has rewritten the page and given the damage a fresh checksum (inferred).
- **redb can panic on a page damaged while it is open.** Every journal call
  catches a panic and returns an error. After that the journal refuses every
  later call, because redb's state after a panic is not trusted. The panic
  message still reaches the process's panic hook. A panic inside a drop during
  another panic cannot be caught and ends the process, and so does any panic in
  a build with `panic = "abort"` or on wasm32.
- **An older copy of the whole file.** A journal restored from a backup is
  undamaged, and a node that opens it signs used numbers again.
- **Damage in several places at once.** The tests flip one bit at a time.
  Damage that also clears redb's two-phase flag, or that hits both the flag
  that picks the commit and the newer commit itself, can open the older commit
  (read from redb 4.6.0 source).
- **A disk that lies about flush.** A disk or virtual disk that acknowledges a
  flush it did not make can lose committed data on power loss. The tests kill a
  process; the kernel still holds its writes. They do not cut power.
- **Turning off two-phase commit or quick repair is not something the tests can
  detect.** Both only matter for a torn write or a crash inside redb's own
  commit sequence that a process kill does not reproduce. Keep both on.
