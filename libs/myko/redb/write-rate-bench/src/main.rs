//! Measures how fast the `myko-redb` journal layout takes events, how much
//! space it uses, and how long it takes to open and replay. See README.md.

mod pg;
mod cost;
mod probe;
mod signing;
mod store;
mod workload;

use std::{
    collections::HashMap,
    fs,
    io::Write as _,
    os::unix::fs::{FileExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use myko_federation::{
    AccessPolicy, AllowAllAccessPolicy, AuthorityPresentation, BatchId, ChangeBatch, CommandId,
    CommandRequest, EventEnvelope, EventJournal, NodeHandle, PrincipalId, ScopeId, ServiceId,
};
use myko_redb::RedbJournal;
use redb::{Database, ReadableDatabase, ReadableTable};
use serde_json::{Value, json};

use store::{CommitMode, EVENTS, LATEST, Phases, Signing, Store};
use workload::{Event, Generator, Mix, envelope};

pub type BenchError = Box<dyn std::error::Error + Send + Sync>;

pub struct Args(pub HashMap<String, String>);

impl Args {
    fn parse(raw: &[String]) -> Result<Self, BenchError> {
        let mut values = HashMap::new();
        for pair in raw.chunks(2) {
            let [name, value] = pair else {
                return Err(format!("{} has no value", pair[0]).into());
            };
            let name = name
                .strip_prefix("--")
                .ok_or_else(|| format!("expected an option, got {name}"))?;
            values.insert(name.to_owned(), value.clone());
        }
        Ok(Self(values))
    }

    pub fn text(&self, name: &str) -> Result<&str, BenchError> {
        Ok(self
            .0
            .get(name)
            .ok_or_else(|| format!("--{name} is required"))?)
    }

    pub fn or<T: FromStr>(&self, name: &str, default: T) -> Result<T, BenchError> {
        self.0.get(name).map_or(Ok(default), |text| {
            text.parse()
                .map_err(|_| format!("--{name} cannot be {text}").into())
        })
    }

    fn mix(&self) -> Result<Mix, BenchError> {
        Ok(Mix::parse(&self.or("mix", "small".to_owned())?)?)
    }

    fn generator(&self, seed: u64) -> Result<Generator, BenchError> {
        let entities = self.or("entities", 100_000)?;
        Ok(Generator::new(seed, self.mix()?, entities))
    }

    fn durability(&self) -> Result<CommitMode, BenchError> {
        Ok(CommitMode::parse(
            &self.or("durability", "immediate".to_owned())?,
        )?)
    }

    fn seconds(&self) -> Result<Duration, BenchError> {
        Ok(Duration::from_secs(self.or("secs", 30)?))
    }

    fn disk(&self) -> Result<probe::Disk, BenchError> {
        probe::Disk::read(&self.or("disk", "nvme0n1".to_owned())?)
    }
}

/// Work done by one run, before it is turned into rates.
#[derive(Default)]
struct Tally {
    latencies: Vec<Duration>,
    acks: Vec<Duration>,
    phases: Phases,
    events: u64,
    item_bytes: u64,
    encoded_bytes: u64,
}

impl Tally {
    fn commit(&mut self, latency: Duration, events: &[Event], encoded_bytes: u64) {
        self.latencies.push(latency);
        self.events += events.len() as u64;
        self.item_bytes += events
            .iter()
            .map(|event| event.item_json.len() as u64)
            .sum::<u64>();
        self.encoded_bytes += encoded_bytes;
    }

    fn merge(&mut self, other: Self) {
        self.latencies.extend(other.latencies);
        self.acks.extend(other.acks);
        self.phases.add(other.phases);
        self.events += other.events;
        self.item_bytes += other.item_bytes;
        self.encoded_bytes += other.encoded_bytes;
    }
}

fn percentiles(name: &str, mut samples: Vec<Duration>) -> Value {
    samples.sort_unstable();
    let at = |per_mille: usize| {
        let index = (samples.len() * per_mille / 1000).min(samples.len().saturating_sub(1));
        samples.get(index).map_or(0.0, Duration::as_secs_f64) * 1e3
    };
    json!({ "of": name, "count": samples.len(), "p50_ms": at(500), "p99_ms": at(990), "max_ms": at(1000) })
}

/// Runs `work` and reports rates with what the disk and CPU did meanwhile.
fn measured(
    args: &Args,
    file: Option<&Path>,
    work: impl FnOnce() -> Result<Tally, BenchError>,
) -> Result<Value, BenchError> {
    let compilers_before = probe::compilers();
    let file_before = file.map(probe::file_bytes);
    let disk = args.disk()?;
    let written = probe::written_by_this_process()?;
    let cpu = probe::cpu()?;
    let started = Instant::now();
    let tally = work()?;
    let wall = started.elapsed().as_secs_f64();
    let cpu = (probe::cpu()? - cpu).as_secs_f64();
    let written = probe::written_by_this_process()? - written;
    let disk = args.disk()?.since(disk);
    let commits = tally.latencies.len() as f64;
    let share = |phase: Duration| phase.as_secs_f64() / wall;
    Ok(json!({
        "args": args.0,
        "events": tally.events,
        "wall_s": wall,
        "events_per_s": tally.events as f64 / wall,
        "commits_per_s": commits / wall,
        "commit": percentiles("commit", tally.latencies),
        "ack": (!tally.acks.is_empty()).then(|| percentiles("ack", tally.acks)),
        "share_of_wall": {
            "encode": share(tally.phases.encode),
            "sign": share(tally.phases.sign),
            "insert": share(tally.phases.insert),
            "commit": share(tally.phases.commit),
        },
        "cpu_cores": cpu / wall,
        "item_bytes": tally.item_bytes,
        "encoded_bytes": tally.encoded_bytes,
        "file_before": file_before,
        "file_after": file.map(probe::file_bytes),
        "process_written_bytes": written,
        "disk_written_bytes": disk.written_bytes,
        "disk_read_bytes": disk.read_bytes,
        "disk_mb_per_s": disk.written_bytes as f64 / wall / 1e6,
        "disk_writes_per_commit": disk.writes as f64 / commits,
        "disk_flushes_per_commit": disk.flushes as f64 / commits,
        "compilers_running": [compilers_before, probe::compilers()],
    }))
}

/// One thread commits `batch` events at a time.
fn write_alone(store: &Store, args: &Args, last: &mut u64) -> Result<Tally, BenchError> {
    let batch: usize = args.or("batch", 1)?;
    let mut generator = args.generator(*last)?;
    let deadline = Instant::now() + args.seconds()?;
    let mut tally = Tally::default();
    while Instant::now() < deadline {
        let events: Vec<Event> = (0..batch).map(|_| generator.event()).collect();
        let written = store.append(*last, &events)?;
        *last += batch as u64;
        tally.phases.add(written.phases);
        tally.commit(written.phases.total(), &events, written.encoded_bytes);
    }
    Ok(tally)
}

/// Every producer commits its own events and waits for the writer lock.
/// The lock also hands out positions, as the node's state lock does.
fn write_contended(store: &Store, args: &Args, last: &mut u64) -> Result<Tally, BenchError> {
    let deadline = Instant::now() + args.seconds()?;
    let position = Mutex::new(*last);
    let mut total = Tally::default();
    let tallies = thread::scope(|scope| {
        let handles: Vec<_> = (0..args.or("producers", 1)?)
            .map(|producer: u64| {
                let position = &position;
                let mut generator = args.generator(*last ^ (producer << 40))?;
                Ok(scope.spawn(move || -> Result<Tally, BenchError> {
                    let mut tally = Tally::default();
                    while Instant::now() < deadline {
                        let event = [generator.event()];
                        let asked = Instant::now();
                        let mut last = position.lock().map_err(|_| "a producer failed")?;
                        let written = store.append(*last, &event)?;
                        *last += 1;
                        drop(last);
                        tally.acks.push(asked.elapsed());
                        tally.phases.add(written.phases);
                        tally.commit(written.phases.total(), &event, written.encoded_bytes);
                    }
                    Ok(tally)
                }))
            })
            .collect::<Result<_, BenchError>>()?;
        handles
            .into_iter()
            .map(|handle| handle.join().map_err(|_| "a producer panicked")?)
            .collect::<Result<Vec<_>, BenchError>>()
    })?;
    for tally in tallies {
        total.merge(tally);
    }
    *last = position.into_inner().map_err(|_| "a producer failed")?;
    Ok(total)
}

/// Producers hand events to one writer, which commits everything waiting in one
/// transaction, up to `batch`. Each producer waits until its event is durable.
fn write_grouped(store: &Store, args: &Args, last: &mut u64) -> Result<Tally, BenchError> {
    let limit: usize = args.or("batch", 1000)?;
    let deadline = Instant::now() + args.seconds()?;
    let (sender, receiver) = mpsc::channel::<(Event, mpsc::Sender<()>)>();
    thread::scope(|scope| {
        let handles: Vec<_> = (0..args.or("producers", 1)?)
            .map(|producer: u64| {
                let sender = sender.clone();
                let mut generator = args.generator(*last ^ (producer << 40))?;
                Ok(scope.spawn(move || {
                    let (acked, ack) = mpsc::channel();
                    let mut acks = Vec::new();
                    while Instant::now() < deadline {
                        let event = generator.event();
                        let asked = Instant::now();
                        if sender.send((event, acked.clone())).is_err() || ack.recv().is_err() {
                            break;
                        }
                        acks.push(asked.elapsed());
                    }
                    acks
                }))
            })
            .collect::<Result<_, BenchError>>()?;
        drop(sender);
        let mut tally = Tally::default();
        while let Ok(first) = receiver.recv() {
            let (events, waiting): (Vec<_>, Vec<_>) = std::iter::once(first)
                .chain(receiver.try_iter().take(limit - 1))
                .unzip();
            let written = store.append(*last, &events)?;
            *last += events.len() as u64;
            for waiter in waiting {
                let _ = waiter.send(());
            }
            tally.phases.add(written.phases);
            tally.commit(written.phases.total(), &events, written.encoded_bytes);
        }
        for handle in handles {
            tally
                .acks
                .extend(handle.join().map_err(|_| "a producer panicked")?);
        }
        Ok(tally)
    })
}

fn run(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let signing = Signing::parse(&args.or("sign", "off".to_owned())?, 7)?;
    let store = Store::open_signed(&path, args.durability()?, args.or("latest", true)?, signing)?;
    let first = store.last_position()?;
    let mut last = first;
    let writer = args.or("writer", "alone".to_owned())?;
    let report = measured(args, Some(&path), || match writer.as_str() {
        "alone" => write_alone(&store, args, &mut last),
        "contended" => write_contended(&store, args, &mut last),
        "grouped" => write_grouped(&store, args, &mut last),
        other => Err(format!("unknown writer {other}").into()),
    })?;
    if report["events"] != json!(last - first) {
        return Err("the tally does not match the positions handed out".into());
    }
    // One more event proves the table contents, whichever writer ran.
    let event = args.generator(!last)?.event();
    store.append(last, std::slice::from_ref(&event))?;
    store.verify(last + 1, Some(&event))?;
    let mut report = report;
    report["signed_entries_checked"] = json!(store.verify_signatures()?);
    Ok(report)
}

/// Appends through `RedbJournal::append` itself. It has no latest table.
fn journal(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let mut last = Store::open(&path, CommitMode::Immediate, false)?.last_position()?;
    let journal = RedbJournal::open(&path)?;
    let node = journal.node_id()?;
    let mut generator = args.generator(last)?;
    let deadline = Instant::now() + args.seconds()?;
    let report = measured(args, Some(&path), || {
        let mut tally = Tally::default();
        while Instant::now() < deadline {
            let event = generator.event();
            let record = envelope(&event, last + 1, node);
            let started = Instant::now();
            journal.append(&record)?;
            tally.commit(started.elapsed(), &[event], 0);
            last += 1;
        }
        Ok(tally)
    })?;
    drop(journal);
    Store::open(&path, CommitMode::Immediate, false)?.verify(last, None)?;
    Ok(report)
}

/// Runs whole commands on a node, to count the durable commits each one costs.
fn commands(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let before = Store::open(&path, CommitMode::Immediate, false)?.last_position()?;
    let node: NodeHandle = RedbJournal::open_node(&path)?;
    let policy: std::sync::Arc<dyn AccessPolicy> = std::sync::Arc::new(AllowAllAccessPolicy);
    node.set_command_access_policy(policy.clone())?;
    let mut generator = args.generator(before)?;
    let deadline = Instant::now() + args.seconds()?;
    let mut report = measured(args, Some(&path), || {
        let mut tally = Tally::default();
        while Instant::now() < deadline {
            let event = generator.event();
            let principal = PrincipalId::new("bench");
            let request = CommandRequest {
                id: CommandId::new(),
                service_id: ServiceId::new("bench"),
                scope_id: ScopeId::new("bench/scope"),
                principal_id: principal.clone(),
                authority: AuthorityPresentation::direct_node(principal),
                resource_claims: Vec::new(),
                application_capabilities: Vec::new(),
                arguments_digest: None,
                command_type: "put".to_owned(),
                payload: event.item_json.clone(),
            };
            let batch = ChangeBatch {
                id: BatchId::new(),
                command_id: request.id,
                service_id: request.service_id.clone(),
                scope_id: request.scope_id.clone(),
                causal_parents: Vec::new(),
                changes: Vec::new(),
                entries: Vec::new(),
            };
            let started = Instant::now();
            let admission = node.admit(request)?;
            let batch = ChangeBatch {
                causal_parents: vec![admission.snapshot().updated_at],
                ..batch
            };
            node.commit(batch.command_id, batch, Vec::new())?;
            tally.commit(started.elapsed(), &[event], 0);
        }
        Ok(tally)
    })?;
    drop(node);
    let appended = Store::open(&path, CommitMode::Immediate, false)?.last_position()? - before;
    let commands = report["events"].as_u64().ok_or("no command count")?;
    report["journal_events_per_command"] = json!(appended as f64 / commands as f64);
    Ok(report)
}

/// Grows a file to `events` events or `gib` GiB in batches of 10,000. With
/// `crash`, leaves the file as a killed process would.
fn fill(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let store = Store::open(&path, args.durability()?, args.or("latest", true)?)?;
    let target = args.or("events", u64::MAX)?;
    let bytes = (args.or("gib", 1e9)? * f64::from(1_u32 << 30)) as u64;
    let mut last = store.last_position()?;
    let mut generator = args.generator(last)?;
    let report = measured(args, Some(&path), || {
        let mut tally = Tally::default();
        while last < target && probe::file_bytes(&path) < bytes {
            let events: Vec<Event> = (0..(target - last).min(10_000))
                .map(|_| generator.event())
                .collect();
            let written = store.append(last, &events)?;
            last += events.len() as u64;
            tally.phases.add(written.phases);
            tally.commit(written.phases.total(), &events, written.encoded_bytes);
        }
        Ok(tally)
    })?;
    store.verify(last, None)?;
    if args.or("crash", false)? {
        println!("{report}");
        std::io::stdout().flush()?;
        // Skips every destructor, so redb never closes the file, and leaves no core dump.
        std::process::exit(0);
    }
    Ok(report)
}

/// Opens a file and reads it back. `how` picks what is read.
fn open(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let how = args.or("how", "replay".to_owned())?;
    let disk = args.disk()?;
    let started = Instant::now();
    let (opened, events) = match how.as_str() {
        "replay" => {
            let journal = RedbJournal::open(&path)?;
            let opened = started.elapsed();
            (opened, journal.replay()?.len() as u64)
        }
        "node" => {
            let node = RedbJournal::open_node(&path)?;
            let read = started.elapsed();
            drop(node);
            (read, 0)
        }
        "stream" => {
            let database = Database::create(&path)?;
            let opened = started.elapsed();
            let read = database.begin_read()?;
            let mut count = 0;
            for row in read.open_table(EVENTS)?.iter()? {
                let (position, bytes) = row?;
                let event: EventEnvelope = serde_json::from_slice(bytes.value())?;
                count += u64::from(event.position.get() == position.value());
            }
            (opened, count)
        }
        "latest" => {
            let database = Database::create(&path)?;
            let opened = started.elapsed();
            let read = database.begin_read()?;
            let mut count = 0;
            for row in read.open_table(LATEST)?.iter()? {
                let (_, value) = row?;
                let (position, bytes) = value.value();
                let event: EventEnvelope = serde_json::from_slice(bytes)?;
                count += u64::from(event.position.get() == position);
            }
            (opened, count)
        }
        "only" => {
            let _database = Database::create(&path)?;
            (started.elapsed(), 0)
        }
        other => return Err(format!("unknown way to open: {other}").into()),
    };
    let total = started.elapsed().as_secs_f64();
    Ok(json!({
        "args": args.0,
        "open_s": opened.as_secs_f64(),
        "total_s": total,
        "events": events,
        "file_bytes": probe::file_bytes(&path),
        "disk_read_bytes": args.disk()?.since(disk).read_bytes,
        "peak_memory_mib": probe::peak_memory_mib()?,
        "compilers_running": probe::compilers(),
    }))
}

/// Where the bytes of the file went, by walking every tree.
fn stats(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let database = Database::create(&path)?;
    let write = database.begin_write()?;
    let stats = write.stats()?;
    let page = stats.page_size() as u64;
    let report = json!({
        "args": args.0,
        "file_bytes": probe::file_bytes(&path),
        "file_blocks_bytes": fs::metadata(&path)?.blocks() * 512,
        "allocated_bytes": stats.allocated_pages() * page,
        "stored_bytes": stats.stored_bytes(),
        "metadata_bytes": stats.metadata_bytes(),
        "fragmented_bytes": stats.fragmented_bytes(),
        "tree_height": stats.tree_height(),
    });
    write.abort()?;
    Ok(report)
}

fn postgres_run(args: &Args) -> Result<Value, BenchError> {
    let url = args.text("url")?;
    let batch: usize = args.or("batch", 1)?;
    let complete = args.or("complete", false)?;
    let mut client = pg::connect(url)?;
    let before = pg::last_id(&mut client)?;
    let size = |client: &mut postgres::Client| -> Result<i64, BenchError> {
        Ok(client
            .query_one("SELECT pg_database_size(current_database())", &[])?
            .get(0))
    };
    let size_before = size(&mut client)?;
    let deadline = Instant::now() + args.seconds()?;
    let mut report = measured(args, None, || {
        let mut total = Tally::default();
        let tallies = thread::scope(|scope| {
            let handles: Vec<_> = (0..args.or("producers", 1)?)
                .map(|producer: u64| {
                    let mut client = pg::connect(url)?;
                    let mut generator = args.generator(before ^ (producer << 40))?;
                    Ok(scope.spawn(move || -> Result<Tally, BenchError> {
                        let mut tally = Tally::default();
                        while Instant::now() < deadline {
                            let events: Vec<Event> =
                                (0..batch).map(|_| generator.event()).collect();
                            let started = Instant::now();
                            let encoded = pg::append(&mut client, &events, complete)?;
                            tally.commit(started.elapsed(), &events, encoded);
                        }
                        Ok(tally)
                    }))
                })
                .collect::<Result<_, BenchError>>()?;
            handles
                .into_iter()
                .map(|handle| handle.join().map_err(|_| "a producer panicked")?)
                .collect::<Result<Vec<_>, BenchError>>()
        })?;
        for tally in tallies {
            total.merge(tally);
        }
        Ok(total)
    })?;
    if json!(pg::last_id(&mut client)? - before) != report["events"] {
        return Err("Postgres holds a different number of events than were sent".into());
    }
    report["database_bytes"] = json!([size_before, size(&mut client)?]);
    Ok(report)
}

/// The disk's floor: write `bytes` and call `fdatasync`, over and over.
/// `grow` appends; otherwise the writes land in an allocated 1 GiB file.
fn fsync(args: &Args) -> Result<Value, BenchError> {
    let path = PathBuf::from(args.text("db")?);
    let bytes: usize = args.or("bytes", 4096)?;
    let grow = args.or("grow", false)?;
    let file = fs::File::create(&path)?;
    let block = vec![0xa5_u8; bytes];
    let span = 1_u64 << 30;
    if !grow {
        for offset in (0..span).step_by(1 << 20) {
            file.write_all_at(&vec![1_u8; 1 << 20], offset)?;
        }
        file.sync_all()?;
    }
    let deadline = Instant::now() + args.seconds()?;
    let report = measured(args, Some(&path), || {
        let mut tally = Tally::default();
        let mut offset = 0;
        while Instant::now() < deadline {
            let started = Instant::now();
            file.write_all_at(&block, if grow { offset } else { offset % span })?;
            file.sync_data()?;
            offset += bytes as u64;
            tally.commit(started.elapsed(), &[], 0);
        }
        Ok(tally)
    });
    fs::remove_file(&path)?;
    report
}

fn main() -> Result<(), BenchError> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (command, options) = raw.split_first().ok_or(
        "usage: write-rate <run|journal|commands|fill|open|stats|postgres|fsync|micro|batch-verify|catchup> [--option value]",
    )?;
    let args = Args::parse(options)?;
    let mut report = match command.as_str() {
        "run" => run(&args),
        "journal" => journal(&args),
        "commands" => commands(&args),
        "fill" => fill(&args),
        "open" => open(&args),
        "stats" => stats(&args),
        "postgres" => postgres_run(&args),
        "fsync" => fsync(&args),
        "micro" => cost::micro(&args),
        "batch-verify" => cost::batch_verify(&args),
        "catchup" => cost::catchup(&args),
        other => Err(format!("unknown command {other}").into()),
    }?;
    report["command"] = json!(command);
    println!("{report}");
    Ok(())
}
