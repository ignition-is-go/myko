# Transaction undo

Myko can reverse an authenticated user's own committed transactions. Undo is append-only: it emits new events that restore the prior state and records a `TransactionUndo` receipt, so history is never rewritten and a transaction cannot be reversed twice.

## Opting entities in

Only entity types declared with `#[myko_item(undoable)]` participate. `is_undoable_entity(entity_type)` reports the registration. A transaction that touched an entity which has not opted in cannot be undone, and neither can anything recorded before it.

## Commands

- `UndoTransaction { transaction_id }` reverses one of the caller's transactions.
- `UndoLastTransaction {}` reverses the caller's latest transaction that has not already been reversed, and returns `None` when nothing is eligible.

Both require an authenticated user. Planning is conflict-checked: if a later transaction changed any affected entity, the whole plan is rejected. There is no implicit overwrite or force mode.

Applications that scope undo to a domain (for example, one editor's edits) use `undo_log_matching` to list eligible transactions and `undo_range_matching` to reverse a checked range, each with a predicate over the transaction history.

## Live history

The undo log is maintained in memory as a bounded live list with field-level diffs cached from committed mutations, so read-only history previews update without replaying the event store. `UndoHistoryBoundary` marks where history becomes durable after startup migrations; transactions before the boundary are not offered for undo.

## What an undo waits for

An undo reads what is on the disk. So it first waits until every command that
wrote before it is at its end and stored, and it holds up nobody meanwhile. It
then looks whether somebody changed what it read, and reads again if so. The
predicate of `undo_range_matching` and `undo_latest_matching` can therefore run
more than once for one transaction, and runs while others write.

## What a crash leaves

An undo hands its events, its receipt and its end to the store as one group,
with `Persister::persist_whole`. A store that can commit the group in one step
leaves all of it or none after a crash. The default writes the events one by
one, so there a crash can leave a part. The PostgreSQL store uses the default.
