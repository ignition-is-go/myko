# myko-node-store

A server's durable store as a node: its rows are signed entries in a journal
in a data folder, and no database is needed. The crate documentation in
`src/lib.rs` says how it behaves.

| Variable | Default | Meaning |
| --- | --- | --- |
| `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS` | 10 | A flush or a close gives up when no write reached the disk for this long. Set it above the slowest commit of the disk: a longer one looks the same as a disk that hangs. A close then gives the history index and the journal the same time each to be closed. 0 never gives up. |
| `MYKO_NODE_STORE_STALL_TIMEOUT_SECS` | 10 | The health report turns unhealthy when writes wait and none was stored for this long, or when one write waited this long while others were stored. 0 never reports it. |
| `MYKO_NODE_STORE_RAISE_LOG_SECS` | 10 | How often a start that raises rows to a new major logs how many are done. 0 never does. |
| `MYKO_NODE_STORE_RETRY_DELAY_MS` | 1000 | The wait between tries to reach a disk that failed. |
| `MYKO_NODE_STORE_MAX_PENDING` | no limit | Writes that may wait for the disk before the store keeps only the last value of each row that nobody waits for and no user made. It does that without this number too, once writes wait and none was stored for `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS`, or for 10 seconds when that is 0. No write blocks. |
| `MYKO_NODE_STORE_GAP_MS` | 5 | How long a flush looks for a moment at which no command runs. A command that is shorter is then whole after a crash, unless others overlap with it for all that time. It is the same when many writes wait for the disk. 0 does not look. An answer comes later by up to this much while others have a command open. |
| `MYKO_NODE_STORE_HISTORY_CACHE_BYTES` | 67108864 | Memory for pages of the history index. |

A supervisor must give the process longer to stop than the store needs to
write what waits. One that kills it sooner loses those writes. The log says
how many are left while the store closes.

A store whose files another build wrote in a format this one does not read is
refused and left as it was. Nothing was released with an older format.

The store notes in which form it first wrote each type at each major. A build
that has another form of the same major gets the rows that it reads exactly. The
others stay as they are, and the health report names them. `docs/stored-types.md`
says when that happens and what to do.

Each try to reach a disk that failed opens the journal again, and an open reads
the whole file to check it for damage. That took 0.5 to 0.6 seconds for a file
of 570 MB that the system had in memory (measured). A large journal therefore
needs a `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS` longer than that read, or a close
gives up on a disk that has come back.

Memory grows with every write, not only with rows. Each rewrite of one field
of a small row added about 4.8 KB of resident memory (measured over 90,000
rewrites).

## Which rows are stored, and which are shared

A type says nothing of it but `transient`. A row goes with the topmost
securable row that its fields lead to. `myko::item::kind` has the rules.

| The type | What this store does with its rows |
|---|---|
| `securable`, and no other securable type is above it | Founds a root for the row with its first write, and stores the row under it. |
| A field leads to such a type | Stores a new row under the root of the row that the field names. A new row that names no such row, only rows that the store does not have, or rows under different roots is stored under the private root. |
| None of them | Stores them under the private root of the node. |
| `transient` | Never gets one. A server hands no write of a transient type to its default store, and this store refuses one that an override brings. |

The principal that a first start founds is the private root. A folder that was
made before rows had roots keeps every row where it is.

A row keeps the root of its first write, also once it is removed. No write is
refused for where its row would go. So:

- A row that is written before its parent, or with none, is under the private
  root and stays there. When its parent is under a root later, a server that is
  given that root does not get the row. `NetworkHealth::not_copied` and
  `Status::not_copied` count such rows by type, and the log names each type
  once. A row that was written before its parent is counted when the parent is
  there, with no start and no other write.
- A row that an earlier build stored under the private root stays there, and so
  does what is written below it. The securable rows among them are counted the
  same way. No other server can be given access to them.
- A row under a root that names another parent later, or none, stays under its
  root. While only servers of the owner hold the root, the write is taken. Once
  a server of another principal holds it, the write is refused with the reason.
  Write a row with a new id in the new place, and remove the old one. The id of
  the old row stays under its root, also when the row is removed.
- A server that is given a root gets every change under it. So a root is not
  given to a server of another principal while a row under it has a change from
  a time when the row named a parent outside that root, or none under it. That
  holds also when the row names its first parent again, and when it is removed.
  The refusal says how many rows of which types. Nothing takes a change out from
  under a root yet, so such a root stays with its owner. The first grant and a
  write that moves a row have one order: the grant sees the write and is
  refused, or the write sees the grant and is refused. More access for a server
  that holds the root already asks nothing again.
- A row of this server never names a parent under a root of another principal
  when it is under a root of its own. Such a write is refused. A row with a new
  id goes there.
- With the network on, a row that names a parent which is not there is kept at
  a start, when the parent is of a type that another server can send: a
  securable root type, or a type below one. The type of the row itself does
  not matter, and neither does `exclude_from_tree` on its field. The parent
  can be a row of another server that has not come yet. The row is removed
  only when this store holds the removal of the parent. With the network off,
  a start removes such a row, as a server with no network does.
- With the network on, a start removes no row for having no owner here, when
  the type that owns it with `owns_many` is one that another server can send.
  The store does not know which owner named a row once the owner is not here.
  So a row whose owner was removed elsewhere stays. A removal that runs on
  this server takes the owned rows as before. With the network off, a start
  removes a row that no owner names.
- A relation removes a row with its parent wherever each of them is.
  `ensure_for` makes a row for every combination where this node may write.
- The store writes nothing under a root that another principal owns, unless a
  grant lets it.

### What other nodes wrote

The store keeps every entry that the node takes, and hands it on as it is. Which
ones are a change of a row here is one rule, in `counts.rs`. An entry counts when
all of this holds:

- The node accepted it.
- It is under the root of a securable row, or this node wrote it.
- A field of its type leads to a securable type, or the type is one, and its
  root is of a type that the type can be under.
- It gives the row the id that it is written under.
- What the owner of this store wrote under a root of its own counts with any
  parent, whatever comes later. Of an entry of somebody else, no parent that
  it names is under a root of another owner than its own root. When a node of
  the owner of the root wrote it, that is all. When a node wrote it by a
  grant, a parent that it names is under the same root, and none under another
  one.
- That root is the home of the row, which is the root of the first change of the
  row that passes the lines above, in the order in which this node stored them.

Rows, history, undo and the feed show what counts and nothing else.
`Status::outside` counts the rest by its reason. So nothing that another node
sends changes a local row, among them every permission, or is in the way of its
undo. Nothing that is received can stop a start either.

An entry can come to count long after it was stored, when its evidence arrives.
A server shows such a change after its next start. The home of a row can move
then to a root with an earlier change. What was written here under the later root
stays in the journal and does not count.

A command that writes under several roots is one command. Its entries reach the
disk in one commit, a crash shows it as one interrupted command, and one undo
takes all of it back.

When a type becomes transient, the rows that an earlier build stored stay in
the journal. The server does not get them, the log and the health say how many
there are, and the health is not bad for it. Take `transient` away again to
have them. A row of another type that belongs to a transient row is removed at the
next start, because its parent is gone then.

## For the author of a command

There is nothing to call and nothing to note. You may rely on this:

1. The disk always holds a beginning of the order in which all writes were made. A crash takes away the newest writes and nothing from the middle.
2. An answer, also an error or a "not found", means that everything written before its end is on the disk. What the command saw is part of that.
3. A command reads its own writes. Others see them at once too, and are answered while it runs. So what a query or a live view shows can be newer than the disk, and a crash can take it away. Only the answer to a command says that something is stored.
4. "May still be stored" comes at once when a commit failed, and when the disk is late, after `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS`. A command whose writes the store did not take, as after a close, is answered "refused". None of it is stored later.

Know this:

5. A crash can cut a command that runs for longer than `MYKO_NODE_STORE_GAP_MS`, and a shorter one when commands overlap without a pause for that long. What it wrote until then stays. Its client was never told "done". See below.
6. Rows that must never be on the disk without each other belong in one call, such as `emit_set_batch`. No crash cuts that.
7. "Done" covers what the command wrote before it returned, with what its writes set off by relations and graph edges. It does not cover a command of a saga that one of its writes set off, nor what a thread writes that it started and did not wait for. Those come later. A crash before they write anything loses them, and nothing lists that.
8. One server has one journal. A server with two does not start.
9. A row in a partition that is removed and set again at the same moment can keep the rows that belong to it. Memory and the disk agree on that. Whoever needs those rows gone removes them too.

## Answers and the disk

Every write gets its place in one order before anybody can see it. That order is
what the disk gets, also for rows in partitions, where memory can change later
than the write is made. So whoever saw a change ends after it in that order, and the
answer waits for its own place only. Nobody notes what a command read.

A long command holds up nobody. A flush looks for a moment at which no command
runs, for `MYKO_NODE_STORE_GAP_MS`. Without one it goes through the commands that
run, where it can at a place where only those run that take longer. It stores
with their entries that they have no end yet. The end of a command is stored
with its last write. How long a command runs counts, and never how long its
writes waited. When more waits than one commit takes, each commit ends by the
same rule, and the time is that in which the writes were made.

A write that the store refuses after it has its place would leave a hole that
others may have built on. The store then stops, as it does with a disk that
fails: writes and answers fail with the cause, and so does the health report.

One batch is signed and stored as a whole, and everything that is written after
it waits for that.

The server cannot see what a client read in a live view before it sent a
command.

## A command that a crash interrupted

A command that is on the disk without its end was interrupted. Nothing takes it
back by itself, because others may have built on it. The next start shows it:

- The log has an error with its name, its id and its person.
- The health report is not good, and names it.
- The report `GetInterruptedCommands` lists it with the rows that it wrote.
- The history of the person has it, with `interrupted` set.

The person can undo it like any other transaction. When somebody changed one of
its rows since, the undo is refused and names the rows. A command that no person
called, such as one of a thread of the server, has no history to undo it from.

A delete that was cut is finished by the start. What belonged to the row, by a
relation or as an edge of a graph, is removed as a part of the same command, so
one undo brings all of it back. When the row is there again, also as one that
this build does not load, nothing of it is removed.

A removed row that this build does not read as it was is left out, with a line
in the log that names it. The start then removes what belonged to it as it does
for any row that is not there, and not as a part of the command. So an undo with
a later build brings back the row alone. What belonged to it is still in the
journal, and somebody has to look for it there.

A change that comes from no command and can write more than one row is such a
command too. It is called `DEL` or `SET` and the type, such as `DEL Machine`.
These are:

- The removal of a row that others belong to, that owns others, or that
  edges end at. It does not matter whether a client publishes it as an event, a
  peer sends it, or the server or a start does it.
- A new row whose type ensures others.
- Events that a client sends together, when one of them removes a row.

When a signed in person sent it, it is in their history, and they can undo it.
Other events that come together stand each for themselves, because they can be
live values, of which only the last is kept when the disk is late. A crash can
leave the first of them.

The command `SeeInterruptedCommands` says that an operator has dealt with it.
It needs the right to write `Server`. The health report is good again, and the list keeps it with `seen` set.

## What the health says of rows that it serves

The health report names what is wrong, and is not good then. What is only not
known is in its field `notKnown`, and changes nothing else. That is so for rows
whose form nothing says. `docs/stored-types.md` has both.

The command `SeeFormNotes` says that an operator saw what is said of a type. It
needs the right to write `Server`. The notes stay in the store, and the health
says it again once there is more of it.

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

"After" is the order in which this node stored its entries, of every root and
of every node. The journal keeps that order with the entries, so an index that
is made again says the same. An undo takes back what its person wrote through
this node. What another node wrote is nobody's transaction here. When it counts and this
node stored it later, it is in the way of an undo, also when the value is the
same.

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
