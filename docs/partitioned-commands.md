# Partitioned generated commands

Generated ID-only deletes and setters resolve existing rows in open partitions.
Bulk deletes group IDs by owning partition. Generated bulk graph connects group
input edges by the schema's destination route, including new rows. Custom
commands are not automatically split: they can opt into
`CommandContext::execute_partitioned_ids` or `execute_partitioned_items`.

An explicit command partition remains authoritative. Shared entity types keep
executing in their original context. Bulk delete ignores missing IDs and counts
unique rows actually deleted, as before. An ID present in multiple open
partitions is ambiguous and rejected before execution; select an explicit
partition to address such a row. Item destinations must resolve and be open
before any group executes. This routing preflight is not a transaction or a
promise that later mutation validation will succeed.

Groups execute in partition-key order. A failure does not stop later groups and
does not roll back earlier writes. Fully successful commands keep their existing
response shape (for example, `deletedCount` or a connect count). If any group
fails, the command returns `CommandError` with `partitionOutcomes`: each entry
names the partition and input IDs and contains either its result or its error.
A failed group may itself have applied some writes; no per-group rollback is
promised. Retry only the necessary work rather than blindly replaying the whole
batch. All groups retain the original request identity and operation provenance.

The optional error field is omitted for ordinary errors, and old errors without
it still deserialize. String-only clients, including the current native client
and MCP execution interface, receive the same outcomes serialized in the error
message, so partial success is not hidden. Raw command-error envelopes and Rust
callers can inspect `partitionOutcomes` structurally.

Exact-endpoint graph sync commands retain their existing scoped semantics; they
are not interpreted as arbitrary multi-partition batches.

## Edges in partitions

An edge finds its two ends in its own partition or among the shared rows. A partition has a graph of its own, so an end in another partition is no end.

A write is refused, before anything of it is stored, when an edge would be without an end after it. The error names the edge. This is asked of one emission as a whole: one row, one batch or one replacement. Its rows can come in any order, and an end and its edge can be new in the same batch. It refuses

- to set a row in another partition while an edge stays where the row was. Set the edge in the same batch, or remove it first.
- to set an edge at a row that the same replacement deletes.
- to set an edge at a row that is neither there nor in the batch.

An end that the edge outlives, `EndpointDeletePolicy::RetainDangling`, has to be there only when the edge comes to name it. An edge type in `EdgeApplyMode::Observe` is not asked.

A row that a write puts into another partition leaves the one that it was in.

Two writes at one time can still part an edge from its end: one moves the end while the other writes the edge. The same is so when the route of a routed end changes, and when a shared end goes while an edge follows a shared write. All of that has its place in the log, so nothing refuses it any more. The edge is then **set aside**. It is in no store and in no query, a warning in the log names it and the end, and the count of rows that are held says so. It is there again as soon as its end is, also after a start. A start never fails for an edge without an end. A later write or removal of the edge replaces what was set aside.

A routed edge is not set aside. It is shown without its end, with a warning.
