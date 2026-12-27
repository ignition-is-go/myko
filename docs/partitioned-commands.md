# Partitioned generated commands

Generated ID-only deletes and setters resolve existing rows in open partitions.
Bulk deletes group IDs by owning partition. Generated bulk graph connects group
input edges by the schema's destination route, including new rows. Custom
commands are not automatically split: they can opt into
`CommandContext::execute_partitioned_ids` or `execute_partitioned_items`.

An explicit command partition remains authoritative. Shared entity types keep
executing in their original context. Bulk delete ignores missing IDs and counts
unique rows actually deleted, as before. An ID names one row of its type. A
row that is set with the key of another partition moves there, so it is in one
partition at most. While another thread moves it, both can show it for a
moment, and the command is then rejected as ambiguous before execution. Item
destinations must resolve and be open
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
