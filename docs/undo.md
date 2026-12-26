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

A shared row that is deleted takes rows in partitions with it, or closes a partition. An undo of the deletion does not bring those rows back. The result names them in `lost`, except the ones that `ensure_for` makes again and that nobody had changed.

## Live history

The undo log is maintained in memory as a bounded live list with field-level diffs cached from committed mutations, so read-only history previews update without replaying the event store. `UndoHistoryBoundary` marks where history becomes durable after startup migrations; transactions before the boundary are not offered for undo.

## What a crash leaves

An undo hands its events, its receipt and its end to the store as one group,
with `Persister::persist_whole`. A store that can commit the group in one step
leaves all of it or none after a crash. The default writes the events one by
one, so there a crash can leave a part. The PostgreSQL store uses the default.
