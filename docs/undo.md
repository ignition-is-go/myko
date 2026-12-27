# Transaction undo

Myko can reverse an authenticated user's own committed transactions. Undo is append-only: it emits new events that restore the prior state and records a `TransactionUndo` receipt, so history is never rewritten and a transaction cannot be reversed twice.

## Opting entities in

Only entity types declared with `#[myko_item(undoable)]` participate. `is_undoable_entity(entity_type)` reports the registration. A transaction that touched an entity which has not opted in cannot be undone, and neither can anything recorded before it.

## Commands

- `UndoTransaction { transaction_id }` reverses one of the caller's transactions.
- `UndoLastTransaction {}` reverses the caller's latest transaction that has not already been reversed, and returns `None` when nothing is eligible.

Both require an authenticated user. Planning is conflict-checked: if a later transaction changed any affected entity, the whole plan is rejected. There is no implicit overwrite or force mode.

Applications that scope undo to a domain (for example, one editor's edits) use `undo_log_matching` to list eligible transactions and `undo_range_matching` to reverse a checked range, each with a predicate over the transaction history.

## Rows that partitions make

When a shared row is created, each partition creates the rows that `ensure_for` asks for. No command makes those rows, so they are no part of the transaction. They go away with the shared row when its creation is undone, as long as the history shows no other write of them. The contents of a row play no part in this, so a type can have generated ids, times and fields that the server stamps. Any later write of such a row by another user, or by the server itself, refuses the undo.

The history holds no mark for these rows. A row counts as made by `ensure_for` when it has the id that `ensure_for_id` gives, and its first write found no row and came from no command.

Rows of a type that no store keeps hold no edit. They never stand in the way of an undo.

A partition closes when the creation of the shared row that opened it is undone, and all of its rows go with it. A row there that a person's command wrote refuses the undo, as any newer dependent does, also when the server wrote it again later. A command counts as a person's when it names a user or a connection. A row that only the server wrote goes.

A shared row that is deleted takes rows in partitions with it, or closes a partition. An undo of the deletion does not bring those rows back. The result names them in `lost`, except the ones that `ensure_for` makes again and that nobody had changed.

Three limits are known:

- When a shared row is created again under the id of one whose creation was undone, a row that a restart brings back can lose a later write of the server without a refusal.
- A range that undoes both the deletion and the creation of a shared row names nothing in `lost` for it, because the row is gone at the end.
- When the creating command also wrote the row that `ensure_for` makes, and the shared row was deleted and that deletion undone, the undo of the creation is refused.

## Rows of other nodes

`PeerRows::show` puts a shared row of another node into memory. No undo changes or removes such a row. One that depends on a row whose creation is undone refuses the undo as a newer dependent. One that replaced or removed what the transaction wrote refuses it too, because no recorded edit left the value that is there. An undo goes over a peer's row only when that has the same value as the transaction left and the history does not hold it. Such rows can come in while an undo reads the history, and it reads again when one of them is a row that it relies on. They wait while it compares and writes.

The history of a node's journal reads one chain. While the journal holds entries of another node, it answers nothing, and every undo is refused.

## What an undo costs

An undo of deletions asks the history once for each type that lost rows, from the oldest deletion on. On a node's journal that reads the removals since then. The undo of a deletion that closed a partition also looks at every row of the types that partitions hold.

## What an undo holds

An undo checks rows as they are and then writes. What the check read stays as it was until the undo has written, so an undo never removes a row that somebody else wrote before it.

It holds shared data, so no shared row is written and no partition opens or closes meanwhile. Of the partitions it holds the ones whose rows the check read:

- An undo of a change in a partition holds that partition.
- An undo that puts back a row of a partition also keeps rows from arriving in the other ones. A write of a row that is there already goes on. When the undo opens a partition, the rows that waited for it still arrive.
- An undo that removes a row on which rows of partitions can depend holds every open partition. A row can depend on another through `belongs_to`, `ensure_for`, `owns_many`, a registered reference or an edge.
- For a routed type it holds the rows of that type, wherever they are.

Everybody who writes there waits for that moment. It lasts as long as the check over the rows in memory and the change in memory. The undo has read the history before it, and waits for the disk after it. A rule of the application that is checked for an undo runs in this moment too, so it must be short and must not wait for another write.

An undo that needs every partition waits for a write that is under way in each of them, and shared writes wait behind it.

A write that follows a shared one can be stored before its partition shows it. The undo counts it as written. In the same way, what an undo does in a partition can be on its way there when somebody writes the row again. The later write stays, in memory and on the disk.

A write that waited comes after the undo. When the undo removed what the row belongs to, the row is removed as after an ordinary deletion of its owner. Its writer had an answer that it was written, and it was, to something that was gone.

An undo that brings a shared row back does not hold the partitions. Each of them makes again what `ensure_for` asks for, after the undo. It looks whether the row is there and makes it in one step, so a row that somebody writes at that time stays. For a type with a resolved route the two are not one step.

A row that this build keeps and does not read, see [stored types](stored-types.md), is there for an undo too. An undo that would write over it or remove it is refused and says so. One that removes what such a row belongs to leaves the row where it is, as an ordinary deletion does.

## When a store refuses a part

What an undo does in partitions goes to the store as one group. A store that takes a group as one takes all of it or none, and after a refusal nothing has changed. A store that takes rows one by one, as the PostgreSQL store does, can refuse one after it took others. The same holds for the shared rows, which follow the partitions. Then memory has what the store took, and the error names those rows. The undo has no receipt.

## Live history

The undo log is maintained in memory as a bounded live list with field-level diffs cached from committed mutations, so read-only history previews update without replaying the event store. `UndoHistoryBoundary` marks where history becomes durable after startup migrations; transactions before the boundary are not offered for undo.

## What an undo waits for

An undo reads what is on the disk. So it first waits until every command that
wrote before it is at its end and stored, and it holds up nobody meanwhile. It
then looks whether somebody changed what it read, and reads again if so. The
predicate of `undo_range_matching` and `undo_latest_matching` can therefore run
more than once for one transaction, and runs while others write.

## What a crash leaves

An undo hands its events, its receipt and its end to the store as one whole,
between `Persister::begin_whole` and `Persister::end_whole`. A store that can
commit the whole in one step leaves all of it or none after a crash. By default
these do nothing and the events are written one by one, so there a crash can
leave a part. The PostgreSQL store uses the default.
