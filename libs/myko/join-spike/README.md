# join-spike

A throwaway spike. It is not for merge and follows no lint of the workspace.

Two server processes run on one machine. Each has its own redb journal, its own node key and types of its own crate. Both know one more crate, which holds the shared project row. They connect over loopback and share one root.

## What the test does

`tests/two_servers.rs` starts both binaries, drives them over WebSocket, and kills them with SIGKILL.

1. A row written at one server shows in a query at the other.
2. Each node holds the rows of the type that its server does not link. The server is handed such a row and cannot parse it.
3. Both servers write the one row that both know, each a field of its own, as whole rows and at the same time. Both fields stay.
4. A grant written at the first lets a reader read at the second, on a query that stays open. Its removal takes the row away from that query.
5. Each server is killed in turn while the other writes on. It comes back on its journal and catches up.
6. Three probes follow that assert nothing and print what happened: a delete with children of each type, a start from an older copy of the journal, and the same with a write before the node has caught up.

Run it with the build limits of the checkout:

```sh
JOIN_SPIKE_SCRATCH=<a folder for journals and logs> cargo test -p join-spike --test two_servers -- --nocapture
```

`JOIN_SPIKE_ONE_DIALS=1` tells only the second server where the first is. The first then waits for the second to notice the loss after a kill.

## Shortcuts

- **The network driver's thread owns the node.** The store asks it for each write and each read with `Peering::with`. The design that this spike serves puts the node on the store's thread.
- **An answer does not wait for the disk.** The persister puts the write on a queue and returns.
- **Memory follows the node by polling.** A thread reads everything under the root every 20 ms, compares it with what memory was last given, and hands the difference to `apply_logged`. A row with a local write on its way is passed over.
- **A local write is a difference of fields.** The persister compares the row with the one that memory last held and writes only the fields that changed.
- **One root.** Every row of the three packages is written under the one project. Rows of other packages, such as the server's own rows of who is connected, stay in memory and are never stored.
- **The second node is on the owner's list from the first start,** as a node that signs nothing. No node joins later, nothing is lent and no vote crosses the network. The first node is the only voter and decides every level alone.
- **The founder is told the package that only the other program links,** so that it can record its level.
- **The roots are given by hand.** The second server gets the ids of the owner and the project as arguments, and the key and the address of the first.
- **A grant is ordered on the standard input** of the first server, and so is its removal. No command writes them.
- **Nobody signs in.** The bearer token is the name. `alice` stands for the owner. `bob` stands for a key that is built into the spike, and the grant names that key as a node.
- **The authorizer is the spike's own.** It asks the node whether the key may read the root and compiles the row access from the answer.
- **No relay, no discovery, loopback only.**
- **No sagas, no ensured rows, no history and no undo** are in the test types.
