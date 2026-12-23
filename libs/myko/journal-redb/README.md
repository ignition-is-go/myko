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
- **A file the journal refuses is not changed.** Opening first reads the file
  through an overlay that keeps every write redb makes in memory. A foreign
  redb file, an unknown layout, an empty, truncated or text file is refused
  byte for byte unchanged (`refusals` tests).
- **A stored record damaged on disk is refused, not served.** Every read
  rebuilds the entry with `myko_entry::stored::read_own_committed`, which
  checks that the header hashes to the entry id the record is stored under and
  that the content matches the header. The rest of the journal still answers.

## What is not protected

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
