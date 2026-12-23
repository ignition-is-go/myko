//! What signing, hashing and checking cost per entry, alone and on the receive
//! path of a node that catches up. See README.md.

use std::{
    fs,
    hint::black_box,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use ed25519_dalek::{Signer as _, Verifier as _};
use redb::{Database, Durability, ReadableDatabase, ReadableTableMetadata, TableDefinition};
use serde_json::{Value, json};

use crate::{
    Args, BenchError, probe,
    signing::{self, Chain, Span},
};

const RECEIVED: TableDefinition<(u32, u64), &[u8]> = TableDefinition::new("bench_received");

fn load() -> Result<Vec<f64>, BenchError> {
    let text = fs::read_to_string("/proc/loadavg")?;
    Ok(text
        .split_whitespace()
        .take(3)
        .filter_map(|field| field.parse().ok())
        .collect())
}

fn content(size: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(size + 32);
    let mut counter = seed;
    while out.len() < size {
        out.extend_from_slice(blake3::hash(&counter.to_le_bytes()).as_bytes());
        counter += 1;
    }
    out.truncate(size);
    out
}

/// Runs `step` until `window` passes and returns operations per second.
fn rate(window: Duration, mut step: impl FnMut(usize)) -> f64 {
    let started = Instant::now();
    let mut count = 0;
    while started.elapsed() < window {
        for _ in 0..64 {
            step(count);
            count += 1;
        }
    }
    count as f64 / started.elapsed().as_secs_f64()
}

/// Single thread: hash content, sign an entry, check an entry.
pub fn micro(args: &Args) -> Result<Value, BenchError> {
    let size: usize = args.or("size", 200)?;
    let window = Duration::from_millis(args.or("ms", 2000)?);
    let load_before = load()?;
    let body = content(size, 1);
    let mut chain = Chain::new(1);
    let key = chain.verifying_key();
    let signed: Vec<Vec<u8>> = (0..1024).map(|i| chain.sign(&content(size, i))).collect();
    let header = &signed[0][..signing::HEADER];
    let signer = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
    let mut failures = 0_u64;
    let hash = rate(window, |_| {
        black_box(blake3::hash(black_box(&body)));
    });
    let sign_header = rate(window, |_| {
        black_box(signer.sign(black_box(header)));
    });
    let sign_entry = rate(window, |_| {
        black_box(chain.sign(black_box(&body)));
    });
    let verify_header = rate(window, |i| {
        let entry = signing::parse(&signed[i % 1024], true).expect("parse");
        failures += u64::from(key.verify(entry.header, &entry.signature).is_err());
    });
    let check_entry = rate(window, |i| {
        let entry = &signed[i % 1024][..];
        failures += u64::from(signing::check_run(&[entry], &key, false).is_err());
    });
    Ok(json!({
        "args": args.0,
        "size": size,
        "content_hash_per_s": hash,
        "ed25519_sign_header_per_s": sign_header,
        "sign_entry_per_s": sign_entry,
        "ed25519_verify_header_per_s": verify_header,
        "check_entry_per_s": check_entry,
        "failures": failures,
        "load": [load_before, load()?],
    }))
}

/// Checks runs of `n` entries of one chain, with one batch or one at a time.
pub fn batch_verify(args: &Args) -> Result<Value, BenchError> {
    let size: usize = args.or("size", 200)?;
    let n: usize = args.or("n", 100)?;
    let window = Duration::from_millis(args.or("ms", 3000)?);
    let load_before = load()?;
    let mut chain = Chain::new(2);
    let key = chain.verifying_key();
    let signed: Vec<Vec<u8>> = (0..n as u64).map(|i| chain.sign(&content(size, i))).collect();
    let refs: Vec<&[u8]> = signed.iter().map(Vec::as_slice).collect();
    let mut failures = 0_u64;
    let mut measure = |batch: bool| {
        rate(window, |_| {
            failures += u64::from(signing::check_run(&refs, &key, batch).is_err());
        }) * n as f64
    };
    let single = measure(false);
    let batched = measure(true);
    // A broken entry must fail the batch, or the batch checked nothing.
    let mut broken = signed.clone();
    broken[n / 2][signing::HEADER] ^= 1;
    let broken: Vec<&[u8]> = broken.iter().map(Vec::as_slice).collect();
    let catches = signing::check_run(&broken, &key, true).is_err();
    Ok(json!({
        "args": args.0,
        "entries_per_s_one_at_a_time": single,
        "entries_per_s_batched": batched,
        "speedup": batched / single,
        "failures": failures,
        "batch_rejects_bad_signature": catches,
        "load": [load_before, load()?],
    }))
}

/// A node that was away receives `entries` from `writers`, checks them with
/// `threads` workers in runs of `chunk`, and with `store` writes each checked
/// run to redb in one durable commit.
pub fn catchup(args: &Args) -> Result<Value, BenchError> {
    let total: usize = args.or("entries", 1_000_000)?;
    let writers: usize = args.or("writers", 10)?;
    let threads: usize = args.or("threads", 1)?;
    let chunk: usize = args.or("chunk", 1000)?;
    let batch = args.or("batch", false)?;
    let store = args.or("store", false)?;
    let mut generator = crate::workload::Generator::new(
        9,
        crate::workload::Mix::parse(&args.or("mix", "small".to_owned())?)?,
        100_000,
    );
    let per_writer = total / writers;
    let mut keys = Vec::new();
    let streams: Vec<Vec<Vec<u8>>> = (0..writers)
        .map(|writer| {
            let mut chain = Chain::new(100 + writer as u64);
            keys.push(chain.verifying_key());
            (0..per_writer)
                .map(|_| chain.sign(&generator.event().item_json))
                .collect()
        })
        .collect();
    let units: Vec<(usize, usize)> = (0..writers)
        .flat_map(|writer| (0..per_writer.div_ceil(chunk)).map(move |index| (writer, index)))
        .collect();
    let spans: Mutex<Vec<Vec<Option<Span>>>> =
        Mutex::new(vec![vec![None; per_writer.div_ceil(chunk)]; writers]);
    let path = store.then(|| args.text("db").map(PathBuf::from)).transpose()?;
    let database = path.as_ref().map(Database::create).transpose()?;
    let next = AtomicUsize::new(0);
    let load_before = load()?;
    let cpu = probe::cpu()?;
    let started = Instant::now();
    let stored = thread::scope(|scope| -> Result<u64, BenchError> {
        let (sender, receiver) = mpsc::sync_channel::<(usize, usize)>(threads * 4);
        let storer = database.as_ref().map(|database| {
            let streams = &streams;
            scope.spawn(move || -> Result<u64, BenchError> {
                let mut stored = 0_u64;
                while let Ok((writer, index)) = receiver.recv() {
                    let mut write = database.begin_write()?;
                    write.set_durability(Durability::Immediate)?;
                    {
                        let mut table = write.open_table(RECEIVED)?;
                        let run = &streams[writer][index * chunk..((index + 1) * chunk).min(per_writer)];
                        for (offset, entry) in run.iter().enumerate() {
                            let sequence = (index * chunk + offset + 1) as u64;
                            table.insert((writer as u32, sequence), entry.as_slice())?;
                        }
                        stored += run.len() as u64;
                    }
                    write.commit()?;
                }
                Ok(stored)
            })
        });
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                let sender = store.then(|| sender.clone());
                let (units, streams, keys, spans, next) = (&units, &streams, &keys, &spans, &next);
                scope.spawn(move || -> Result<(), BenchError> {
                    loop {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(writer, index)) = units.get(at) else { return Ok(()) };
                        let run = &streams[writer][index * chunk..((index + 1) * chunk).min(per_writer)];
                        let refs: Vec<&[u8]> = run.iter().map(Vec::as_slice).collect();
                        let span = signing::check_run(&refs, &keys[writer], batch)?;
                        spans.lock().map_err(|_| "poisoned")?[writer][index] = Some(span);
                        if let Some(sender) = &sender {
                            sender.send((writer, index)).map_err(|_| "storer stopped")?;
                        }
                    }
                })
            })
            .collect();
        drop(sender);
        for worker in workers {
            worker.join().map_err(|_| "a worker panicked")??;
        }
        match storer {
            Some(storer) => storer.join().map_err(|_| "the storer panicked")?,
            None => Ok(0),
        }
    })?;
    let wall = started.elapsed().as_secs_f64();
    let cpu = (probe::cpu()? - cpu).as_secs_f64();
    let load_after = load()?;
    for writer in spans.into_inner().map_err(|_| "poisoned")? {
        let writer: Option<Vec<Span>> = writer.into_iter().collect();
        signing::stitch(&writer.ok_or("a run was never checked")?)?;
    }
    // Read back what was stored and check it again, untimed.
    let mut read_back = 0_u64;
    if let Some(database) = &database {
        let read = database.begin_read()?;
        let table = read.open_table(RECEIVED)?;
        read_back = table.len()?;
        for (writer, key) in keys.iter().enumerate() {
            let rows: Vec<Vec<u8>> = table
                .range((writer as u32, 0)..=(writer as u32, u64::MAX))?
                .map(|row| row.map(|(_, value)| value.value().to_vec()))
                .collect::<Result<_, _>>()?;
            let refs: Vec<&[u8]> = rows.iter().map(Vec::as_slice).collect();
            signing::stitch(&[signing::check_run(&refs, key, true)?])?;
        }
    }
    let checked = writers * per_writer;
    if store && (stored != checked as u64 || read_back != stored) {
        return Err(format!("stored {stored}, read back {read_back}, checked {checked}").into());
    }
    if let Some(path) = path {
        drop(database);
        fs::remove_file(path)?;
    }
    Ok(json!({
        "args": args.0,
        "entries": checked,
        "wall_s": wall,
        "entries_per_s": checked as f64 / wall,
        "cpu_cores": cpu / wall,
        "stored": stored,
        "read_back_and_checked": read_back,
        "load": [load_before, load_after],
    }))
}
