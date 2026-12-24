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
  through an overlay that keeps every write redb makes in memory. A foreign
  redb file, an unknown layout, an empty, truncated or text file is refused
  byte for byte unchanged (`refusals` tests).
- **A stored record damaged on disk is refused, not served.** Every read
  rebuilds the entry with `myko_entry::stored::read_own_committed`, which
  checks that the header hashes to the entry id the record is stored under and
  that the content matches the header. The rest of the journal still answers.

## What is not protected

The journal does not try to detect arbitrary damage to its file. Entries
verify themselves by id, standing is cross-checked, and the rest belongs to the
storage layer. In 3,000 random single-bit flips of a closed journal of 301
entries (measured), 2,280 made some calls refuse, 6 made `open` refuse (2 of
them panics inside redb), 77 made redb panic in a later call, 246 made `entry`
answer `None` for a stored entry, 262 gave a wrong index or start answer, and
129 had no effect. No flip served an entry with other content or another
standing, and no panic left the journal.

- **A node needs a writable data folder.** `open` makes the lock file, the
  temporary file and a new journal there, and removes a stale temporary file.
  In a read-only folder it refuses unless the lock file is already there and
  nothing needs to be removed.
- **redb can panic on a damaged file.** `open` catches a panic and refuses
  with `OpenError::Unreadable`. Every journal call catches one too and returns
  an error; after that the journal refuses every later call, because redb's
  state after a panic is not trusted. Reopen to try again. The panic message
  still reaches the process's panic hook, which prints it by default.
  `damage_that_makes_redb_panic_comes_back_as_an_error` flips bytes that made
  redb panic and requires that no panic leaves the journal.
  This needs a build that unwinds. With `panic = "abort"`, and on wasm32, a
  panic inside redb still ends the process.
- **A damaged key makes `entry` answer `None`.** The record is still in the
  file under a key that no longer matches, so a lookup by id misses it
  (measured). Damage to the place index can also hide a chain's top, and the
  node above takes its next entry number from that top (read from code).
- **A damaged start count repeats a start.** A flip that lowers the stored
  count makes `start` return a count already used. A start count only marks
  the run that wrote an entry: an entry's number comes from the top of its
  chain in the journal, and its id includes a random salt (read from code).
  So a repeated start cannot reuse an entry number or an id. It can make two
  runs' entries carry the same start count. A flip that raises the count only
  skips counts.

- **A disk that lies about flush.** A disk or virtual disk that acknowledges a
  flush it did not make can lose committed data on power loss. The tests kill a
  process; the kernel still holds its writes. They do not cut power.
- **Later damage to index pages.** redb's quick repair skips the checksum walk
  at open, and ordinary reads check no page checksum (read from redb 4.6.0
  source). Damage to a record's bytes is caught by the entry id check above.
  Damage to the `places`, `forks`, `set_aside` or `chains` pages, or to redb's
  own tree pages, is not detected and can make reads wrong or fail.
- **Turning off two-phase commit or quick repair is not something the tests can
  detect.** Both only matter for a torn write or a crash inside redb's own
  commit sequence that a process kill does not reproduce. Keep both on.
