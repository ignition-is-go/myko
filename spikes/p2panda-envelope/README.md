# p2panda envelope spike

Tests whether `p2panda-core` 0.8.3 can carry our entry and `p2panda-sync` 0.8.3
can catch up one log. Standalone Cargo workspace.

- `cargo test --test criteria -- --nocapture` runs each criterion; lines start with `RESULT`.
- `cargo run --release --bin bench` prints write, verify and catch-up rates.
- `node serve <file> 2000` and `node fetch <file>` sync one log between two
  processes over iroh 1.7 (direct IP, no relay), then resume after a gap.

`MemStore` stands in for a redb journal. It implements p2panda-store's
`LogStore` trait.
