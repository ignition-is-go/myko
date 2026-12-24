# myko-node-store

A server's durable store as a node: its rows are signed entries in a journal
in a data folder, and no database is needed. The crate documentation in
`src/lib.rs` says how it behaves.

| Variable | Default | Meaning |
| --- | --- | --- |
| `MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS` | 10 | A flush or a close gives up when no write reached the disk for this long. Set it above the slowest commit of the disk: a longer one looks the same as a disk that hangs. 0 never gives up. |
| `MYKO_NODE_STORE_STALL_TIMEOUT_SECS` | 10 | The health report turns unhealthy when writes wait and none was stored for this long, or when one write waited this long while others were stored. 0 never reports it. |
| `MYKO_NODE_STORE_RETRY_DELAY_MS` | 1000 | The wait between tries to reach a disk that failed. |
| `MYKO_NODE_STORE_MAX_PENDING` | no limit | Writes that may wait for the disk before a write blocks. |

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
