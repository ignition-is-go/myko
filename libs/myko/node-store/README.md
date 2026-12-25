# myko-node-store

A server's durable store as a node: its rows are signed entries in a journal
in a data folder, and no database is needed. The crate documentation in
`src/lib.rs` says how it behaves.

| Variable | Default | Meaning |
| --- | --- | --- |
| `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS` | 10 | A flush or a close gives up when no write reached the disk for this long. Set it above the slowest commit of the disk: a longer one looks the same as a disk that hangs. 0 never gives up. |
| `MYKO_NODE_STORE_STALL_TIMEOUT_SECS` | 10 | The health report turns unhealthy when writes wait and none was stored for this long, or when one write waited this long while others were stored. 0 never reports it. |
| `MYKO_NODE_STORE_RETRY_DELAY_MS` | 1000 | The wait between tries to reach a disk that failed. |
| `MYKO_NODE_STORE_MAX_PENDING` | no limit | Writes that may wait for the disk before the store keeps only the last value of each row that nobody waits for and no user made. It does that without this number too, once the oldest write has waited for `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS`, or for 10 seconds when that is 0. No write blocks. |
| `MYKO_NODE_STORE_HISTORY_CACHE_BYTES` | 67108864 | Memory for pages of the history index. |

A supervisor must give the process longer to stop than the store needs to
write what waits. One that kills it sooner loses those writes. The log says
how many are left while the store closes.

A store that another build wrote, in a form this one does not read, is refused
and left as it was. Nothing was released with an older form.

Each try to reach a disk that failed opens the journal again, and an open reads
the whole file to check it for damage. That took 0.5 to 0.6 seconds for a file
of 570 MB that the system had in memory (measured). A large journal therefore
needs a `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS` longer than that read, or a close
gives up on a disk that has come back.

Memory grows with every write, not only with rows. Each rewrite of one field
of a small row added about 4.8 KB of resident memory (measured over 90,000
rewrites).

## For the author of a command

You may rely on this:

1. An answer "done" means that all the command wrote, and all it saw, is on the disk.
2. A kill leaves all of what a command wrote, or nothing. The commands that it calls are part of it.
3. A command reads its own writes. Others see them at once too, and get no answer before yours is stored.
4. "May still be stored" comes at the latest after `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS`, and names who is waited for.

You must do this:

5. Keep a command short, or call `ctx.what_i_wrote_stands()` after each step that is a whole. Only a `CommandContext` has it.
6. Read through the context, by id where you can. A list, a count or a search rests on the whole type.
7. Call `ctx.read_out_of_sight()` when you read a cell or a cache that you did not ask the context for.
8. Do not flush in a command that wrote something. That returns an error, because it would wait for itself.
9. Do not wait in a command for the answer of another that reads what you wrote. It gets "may still be stored".

## Answers and the disk

A command changes the rows in memory while it runs, and everybody sees them
before they are saved. So the server notes what each command reads. A command
is saved with, or after, every unsaved change of another one that it can have
seen, and its answer waits for that. Nobody splits a running command. Who saw
nothing of it does not wait for it.

The other design was to keep the changes of a running command to itself and to
show them at its end. It would not need the notes. It was not taken, for two
reasons.

- Services rely on what it takes away. A command reads its own writes through
  queries, reports and relations. Event handlers and live views react while a
  command runs, and a long import shows its progress.
- It is much larger. Every store, query, report, view, relation, graph index,
  search index and permission check needs a second version of the rows for each
  running command, and two commands that wrote one row need a rule for the end.

A command waits for more than it must in these cases. The cost is a later answer
while the other command runs, and never a wrong one.

- One row by its id counts as that row. Everything else counts as the type: a
  query, a count, a view, a search, the edges of a graph. More than 1,024 rows of
  one type count as the type.
- A command rests on every change of a permission.
- A query, report or view that takes the whole registry rests on every type.
- What a command read before `what_i_wrote_stands` counts for its later parts.
- Commands that reach the disk together are one commit. A row that is refused
  there refuses all of them.

Two commands that read each other's rows are saved together. A load and a
flush wait for the end of the commands that run. A close waits too, for at most
the flush time, and stores nothing of those that have not ended by then. An undo
waits for the end of a running command that is in its way for at most the flush
time, and then names it.

The server cannot see what a client read in a live view before it sent a
command.

## A checked batch

A batch that is written with `Persister::persist_checked`, as a policy is, is
one commit. A crash leaves all of it or none. The call returns once the batch is
queued, as every other write does, so a crash right after it can lose the whole
batch.

## Undo

An undo is one commit. Its entries, its receipt and the statement that it is at
its end reach the disk together, before the command answers. A crash leaves all
of it or none.

An undo whose commit fails answers with an error. It is applied all the same,
and is stored whole when the disk is back, as every write that was accepted is.

A transaction is an id and a user together, because clients choose the ids. It
ends once. A later change with the same id and user is no part of it, and is in
the way of an undo like any other change.

A change of another user is in the way of an undo when it came after the
transaction's first change of the row. A change of the same user is in the way
when it came after the last one.

When the right that a change was written under is withdrawn, the change is no
part of the history. It is in the way of no undo, and no undo puts its value
back. A transaction that wrote over it knew the value below only through it. So
the two show as a collision, and the undo of that transaction is refused until
somebody writes the field again. An undo that was made before the right was
withdrawn stands, with the value it put back, since that is a change of the node
that made the undo. A node that writes under a statement alone says of no
transaction that it is at its end, so its changes are never undone (measured,
`tests/reversal.rs`). The right of a node on the owner's list is no statement,
and nothing withdraws it yet.

A write that changes nothing leaves an entry when somebody else wrote the row
last. That entry says that somebody relies on the row.

`history.redb` is an index over the journal, and holds nothing else. A start
checks all of it. A file that is damaged or of another journal is made again
from the journal, and the log says so. When the index fails while the store
runs, it is made again beside the running store. Writes go on, and history and
undo refuse until it is there. Damage to a page that nobody reads shows at the
next start.

## A damaged journal

A start refuses a damaged journal by name and leaves the file as it is. A page
that the disk returns damaged while the store runs is an error of the call that
reads it. The store then reads the whole file again. If the file is good, the
store goes on. If not, the node stops: every write, flush, undo, read of the
history and close returns that the journal cannot be read any more, the health
report says so, and what waited for the disk is lost. The process and the rows
in its memory stay. Restore the data folder and start again.

## A process that starts programs

A store that is dropped lets go of its locks at once, also while the process
starts another program, so the same process can open the folder again.
