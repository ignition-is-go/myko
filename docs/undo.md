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
