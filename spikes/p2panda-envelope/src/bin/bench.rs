//! Write and verify rates of the envelope, and in-process catch-up of
//! 100,000 entries across 1,000 chains with a third withheld.
//! Run with `--release`. Prints one RESULT line per run, five runs each.

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use p2panda_envelope_spike::*;

const NODE: [u8; 32] = [7; 32];

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let n = 50_000;
    let entry = Entry::new(NODE, "acme_items::Widget@3", b"subject-0001", &change_300());
    for run in 0..5 {
        let mut w = Writer::new(NODE);
        let t = Instant::now();
        let ops: Vec<_> = (0..n).map(|_| w.write(chain_id(1), &entry)).collect();
        let write = n as f64 / t.elapsed().as_secs_f64();
        let raw: Vec<_> = ops.iter().map(|o| (o.header.encode(), o.body.as_ref().unwrap().to_bytes())).collect();
        let t = Instant::now();
        for (h, b) in &raw {
            verify_raw(h, Some(b)).unwrap();
        }
        let verify = n as f64 / t.elapsed().as_secs_f64();
        let hdr = raw.iter().map(|(h, _)| h.len()).sum::<usize>() as f64 / n as f64;
        println!("RESULT envelope run={run} n={n} write_per_s={write:.0} verify_per_s={verify:.0} header_bytes_mean={hdr:.1} body_bytes=512 encoded_fields_bytes={}", 16 + 32 + 12 + 20 + 12 + 300);
    }

    for run in 0..3 {
        let mut w = Writer::new(NODE);
        let src = MemStore::default();
        let mut withheld = HashSet::new();
        let chains: Vec<ChainId> = (0..1000u32).map(|i| { let mut c = [0u8; 32]; c[..4].copy_from_slice(&i.to_le_bytes()); c }).collect();
        for (ci, c) in chains.iter().enumerate() {
            for j in 0..100 {
                let op = w.write(*c, &entry);
                if (ci * 100 + j) % 3 == 1 {
                    withheld.insert(op.hash);
                }
                src.ingest(op);
            }
        }
        let author = w.key.verifying_key();
        let dst = MemStore::default();
        let logs = BTreeMap::from([(author, chains.clone())]);
        let t = Instant::now();
        let (_, (m, r)) = sync_in_process(src.view(withheld.clone()), src.clone(), dst.clone(), dst.clone(), logs).await?;
        let secs = t.elapsed().as_secs_f64();
        println!("RESULT catchup run={run} ops={} withheld={} secs={secs:.2} ops_per_s={:.0} recv_bytes={}", r.len(), withheld.len(), r.len() as f64 / secs, m.received_bytes);
    }
    Ok(())
}
