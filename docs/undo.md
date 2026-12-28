# Transaction undo

Myko can reverse an authenticated user's own committed transactions. Undo is append-only: it emits new events that restore the prior state and records a `TransactionUndo` receipt, so history is never rewritten and a transaction cannot be reversed twice.

## Opting entities in

Only entity types declared with `#[myko_item(undoable)]` participate. `is_undoable_entity(entity_type)` reports the registration. A transaction that touched an entity which has not opted in cannot be undone, and neither can anything recorded before it.

## Commands

- `UndoTransaction { transaction_id }` reverses one of the caller's transactions.
- `UndoLastTransaction {}` reverses the caller's latest transaction that has not already been reversed, and returns `None` when nothing is eligible.

Both require an authenticated user. Planning is conflict-checked: if a later transaction changed any affected entity, the whole plan is rejected. There is no implicit overwrite or force mode.

Applications that scope undo to a domain (for example, one editor's edits) use `undo_log_matching` to list eligible transactions and `undo_range_matching` to reverse a checked range, each with a predicate over the transaction history.

## The rule

An undo puts the rows that its transactions wrote back as they were. Where that removes a row, everything goes with it that an ordinary deletion of the row takes:

- the rows that name it by `belongs_to`, and the rows that it lists by `owns_many`,
- the rows that `ensure_for` made for it,
- the edges at it whose type says that they go with that end,
- every row of the partition that it opened, of a keyed type or a routed one,
- and what goes with each of those, until nothing is added.

The undo and the deletion find these rows with the same code, so the two cannot differ. The undo reads them from the rows as it would leave them. A row that the same range brings back counts as there, and one that it removes counts as gone.

An undo is allowed when both of these hold:

1. Every row that goes is the work that it undoes, or a row that only the server wrote. A row that a person wrote and that the undo does not reverse refuses it.
2. It takes from no row that stays what that row stands on: the row that it belongs to, the rows that it was ensured for, both ends of an edge, the list of an owner that has it, the rows that it refers to, and an open partition where it lives.

A row that the undo moves to another partition is gone from the one that it leaves. An edge has its ends in its own partition or among the shared rows. An owner's list counts for the rows beside the owner in the same way. The other relations reach into every partition.

What a row lacked before the undo is not taken by it, and is no reason to refuse. So a row that refers to a row that is long gone can be edited, and the edit undone.

A command counts as a person's when it names a user or a connection. Who wrote a row is read from the history, not from the row. So a type can have generated ids, times and fields that the server stamps.

An undo never forces. A refusal changes nothing and names one row.

## What is refused, and why

| The undo answers | When | Why |
| --- | --- | --- |
| `conflicts with later edits` | A row that it would set back or remove was written since by another transaction. | The later value would be lost. |
| `undo would change a newer dependent Type:id` | A row that a person wrote would go with it: under a parent, at the end of an edge, in a partition that would close, or under a row that `ensure_for` made. | It is not the caller's work. |
| `undo would change a newer dependent Type:id` | A row that stays lists a row that goes in `owns_many`, or refers to it. | A deletion writes the list again and leaves a reference hanging. An undo does neither to the row of another. |
| `undo would change a newer dependent Type:id` | A row of another partition belongs to a row that goes. | A deletion does not look in another partition and leaves the row. The next start removes it, because what it belongs to is nowhere. |
| `Type:id endpoint A does not exist: Type:id, which the undo would move away` | It moves a row to another partition, and an edge that it neither moves nor removes needs the row where it is. | The edge would have no end. |
| `undo would leave Type:id in the list of no owner` | It takes a row that a person wrote out of a list, moves it away from its owner, or brings it back, and no owner beside it lists the row. | The next start removes a row of an owned type that no list has. |
| `undo has a missing dependency Type:id` | A row that it brings back belongs to a row, was ensured for one, or is an edge at one, and that row is not there at the end. The same when a row further up is not there, however old that is. | A start would remove it, or set the edge aside. |
| `undo has a missing reference Type:id` | A row that it brings back refers to a row that is not there at the end, and did not refer to it before the undo, or the undo removes that row. | The reference would hang. |
| `Type:id cannot be restored: partition P is not open` | A row that it brings back lives in a partition that is closed. | Nothing could show or store it. |

All of this holds for a single undo and for a range alike. A range is judged by where all of it ends, so it can remove a row together with the edge at it, and it cannot bring an edge back to a row that it removes.

## What goes without a refusal

A row that only the server wrote holds nobody's work. It goes with the undo. So does a row of the server that no list has after the undo, at the next start. The result names it in `lost`, unless it is a row that `ensure_for` made and that nothing wrote since. A row counts as made by `ensure_for` when it has the id that `ensure_for_id` gives, and its first write found no row and came from no command.

Rows of a type that no store keeps hold no edit. They never stand in the way of an undo, and are not named.

A row that the history does not know is taken as a person's, and refuses.

A shared row that is deleted takes rows in partitions with it, or closes a partition. An undo of the deletion does not bring those rows back. The result names them in `lost`, except the ones that `ensure_for` makes again and that nobody had changed.

## Lists of owned rows

When a row goes that another lists by `owns_many`, the server writes the list again without it. That write is stored as a part of the command that removed the row, so a start reads the list as it was left.

Nobody wrote that list. So an undo of the command does not set the list back to an old value. It puts the id into the list as it is now: behind the nearest row that stood before it, or else ahead of the nearest one that stood after it, or else at the end. The list can have been written since, by anybody. When the owner itself is gone, the undo is refused as a conflict.

A list that a person edited is undone as every other row, and needs the list unchanged. When that undo would leave a row of a person in no list, it is refused. An ordinary edit of a list is not, because a row can leave one list and enter another in two commands.

## Known limits

- An undo that sets back a shared row can change where a routed row of another person lives, when the route of that row reads the shared one. The row is then kept outside every partition and shown nowhere, as after an ordinary edit of the shared row. It is not removed, and it shows again when a partition takes it. The undo does not see this, because a route may read anything.
- The undo of a deletion can leave a list with a value that no recorded edit left, when the list was written since. Whoever undoes that later edit of the list then gets a refusal that says so.
- A command can delete a shared row and then write a row again that went with it. The undo removes that row as one that the command made. It does not bring the older one back and names nothing in `lost` for it.
- A range that undoes both the deletion and the creation of a shared row names nothing in `lost` for it, because the row is gone at the end.
- The rows of a closed partition stay in the journal. When the row that opened it is made again under the same id, a restart brings them back. Undo neither causes nor mends that.

## Rows of other nodes

`PeerRows::show` puts a shared row of another node into memory. No undo changes or removes such a row. One that depends on a row whose creation is undone refuses the undo as a newer dependent. One that replaced or removed what the transaction wrote refuses it too, because no recorded edit left the value that is there. An undo goes over a peer's row only when that has the same value as the transaction left and the history does not hold it. Such rows can come in while an undo reads the history, and it reads again when one of them is a row that it relies on. They wait while it compares and writes.

The history of a node's journal reads one chain. While the journal holds entries of another node, it answers nothing, and every undo is refused.

## What an undo costs

An undo that removes rows finds what goes with them by the indexes of the relationships and of the edges, so it reads the rows that go and not the rows of their types. Two things are read in full: a routed type, whose rows can be anywhere, and a type that is asked about for the first time, whose index is built then. It asks the history once for the rows that go, and once more when its second look finds a row that the first did not.

An undo of deletions asks the history once for each type that lost rows, from the oldest deletion on. On a node's journal that reads the removals since then. The undo of a deletion that closed a partition also looks at every row of the types that partitions hold.

## What an undo holds

An undo checks rows as they are and then writes. What the check read stays as it was until the undo has written, so an undo never removes a row that somebody else wrote before it.

It holds shared data, so no shared row is written and no partition opens or closes meanwhile. Of the partitions it holds the ones whose rows the check read:

- An undo of a change in a partition holds that partition.
- An undo that puts back a row of a partition also keeps rows from arriving in the other ones. A write of a row that is there already goes on. When the undo opens a partition, the rows that waited for it still arrive.
- An undo that removes a shared row on which rows of partitions can depend holds every open partition. A row can depend on another through `belongs_to`, `ensure_for`, `owns_many`, a registered reference or an edge.
- An undo that removes a row of a partition looks for what goes with it in that partition and in shared data, as a deletion does. It looks in every partition for the rows that stay and name what goes, as a start does. So it holds every open partition when a type that is kept in the partitions can name the row: through `belongs_to`, `ensure_for` or `owns_many` to its type, or through a registered reference.
- An undo that brings back a row which names a row of another partition holds that partition too.
- For a routed type it holds the rows of that type, wherever they are.

Everybody who writes there waits for that moment. It lasts as long as the check over the rows in memory and the change in memory. The undo has read the history before it, and waits for the disk after it. A rule of the application that is checked for an undo runs in this moment too, so it must be short and must not wait for another write.

An undo that needs every partition waits for a write that is under way in each of them, and shared writes wait behind it.

A write that follows a shared one can be stored before its partition shows it. The undo counts it as written. In the same way, what an undo does in a partition can be on its way there when somebody writes the row again. The later write stays, in memory and on the disk.

A write that waited comes after the undo. When the undo removed what the row belongs to, the row is removed as after an ordinary deletion of its owner. Its writer had an answer that it was written, and it was, to something that was gone. The undo cannot name such a row, because it came after the undo looked. An edge that was written then is set aside in place of that, see [edges in partitions](partitioned-commands.md#edges-in-partitions).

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
