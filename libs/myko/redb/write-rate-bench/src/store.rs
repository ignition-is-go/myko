//! The journal layout of `myko-redb` plus the latest-value table the Postgres
//! store keeps, with any number of events per transaction.
//!
//! `RedbJournal::append` commits exactly one event and has no latest table, so
//! batches and the latest table need raw redb. The table names, key and value
//! encodings, and per-event checks below copy `append`.

use std::{
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use myko_federation::{EventJournal, NodeId};
use myko_redb::RedbJournal;
use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
};

use crate::{
    BenchError,
    signing::{self, Chain},
    workload::{Event, encode, envelope},
};

pub const EVENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("myko_events");
const ORIGINS: TableDefinition<&[u8], u64> = TableDefinition::new("myko_event_origins");
pub const LATEST: TableDefinition<(&str, &str), (u64, &[u8])> =
    TableDefinition::new("bench_latest");
/// One signature per commit in a grouped chain, keyed by the commit's last position.
pub const GROUP_SIGNATURES: TableDefinition<u64, &[u8]> = TableDefinition::new("bench_group_signatures");

/// How each stored event is signed.
pub enum Signing {
    Off,
    /// Every entry is hashed, linked and signed.
    Entry(Mutex<Chain>),
    /// Every entry is hashed and linked; one signature covers each commit.
    Group(Mutex<Chain>),
}

impl Signing {
    pub fn parse(text: &str, seed: u64) -> Result<Self, String> {
        match text {
            "off" => Ok(Self::Off),
            "entry" => Ok(Self::Entry(Mutex::new(Chain::new(seed)))),
            "group" => Ok(Self::Group(Mutex::new(Chain::new(seed)))),
            other => Err(format!("unknown signing {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CommitMode {
    Immediate,
    TwoPhase,
    QuickRepair,
    None,
}

impl CommitMode {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "immediate" => Ok(Self::Immediate),
            "two-phase" => Ok(Self::TwoPhase),
            "quick-repair" => Ok(Self::QuickRepair),
            "none" => Ok(Self::None),
            other => Err(format!("unknown durability {other}")),
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct Phases {
    pub encode: Duration,
    pub sign: Duration,
    pub insert: Duration,
    pub commit: Duration,
}

impl Phases {
    pub fn add(&mut self, other: Self) {
        self.encode += other.encode;
        self.sign += other.sign;
        self.insert += other.insert;
        self.commit += other.commit;
    }

    pub fn total(self) -> Duration {
        self.encode + self.sign + self.insert + self.commit
    }
}

pub struct Written {
    pub phases: Phases,
    pub encoded_bytes: u64,
}

pub struct Store {
    pub database: Database,
    pub node: NodeId,
    pub mode: CommitMode,
    pub latest: bool,
    pub signing: Signing,
}

impl Store {
    pub fn open(path: &Path, mode: CommitMode, latest: bool) -> Result<Self, BenchError> {
        Self::open_signed(path, mode, latest, Signing::Off)
    }

    pub fn open_signed(
        path: &Path,
        mode: CommitMode,
        latest: bool,
        signing: Signing,
    ) -> Result<Self, BenchError> {
        // Creates the metadata and tables exactly as a node would.
        let node = RedbJournal::open(path)?.node_id()?;
        Ok(Self {
            database: Database::create(path)?,
            node,
            mode,
            latest,
            signing,
        })
    }

    pub fn last_position(&self) -> Result<u64, BenchError> {
        let read = self.database.begin_read()?;
        let table = read.open_table(EVENTS)?;
        Ok(table.last()?.map_or(0, |(position, _)| position.value()))
    }

    /// Checks that `last` is durable, counted, and the latest value of `event`.
    pub fn verify(&self, last: u64, event: Option<&Event>) -> Result<(), BenchError> {
        let read = self.database.begin_read()?;
        let events = read.open_table(EVENTS)?;
        let origins = read.open_table(ORIGINS)?;
        if events.len()? != last || origins.len()? != last || self.last_position()? != last {
            return Err(format!(
                "expected {last} events, found {} events and {} origins",
                events.len()?,
                origins.len()?
            )
            .into());
        }
        if let (true, Some(event)) = (self.latest, event) {
            let latest = read.open_table(LATEST)?;
            let row = latest
                .get((event.item_type.as_str(), event.item_id.as_str()))?
                .ok_or("the last event has no latest row")?;
            let (position, encoded) = row.value();
            let stored = events.get(last)?.ok_or("the last event is missing")?;
            if position != last || encoded != stored.value() {
                return Err("the latest row does not hold the last event".into());
            }
        }
        Ok(())
    }

    /// Reads every stored event back and checks its chain and signatures.
    /// Returns how many entries were checked.
    pub fn verify_signatures(&self) -> Result<u64, BenchError> {
        let (signed, key) = match &self.signing {
            Signing::Off => return Ok(0),
            Signing::Entry(chain) => (true, chain.lock().map_err(|_| "poisoned")?.verifying_key()),
            Signing::Group(chain) => (false, chain.lock().map_err(|_| "poisoned")?.verifying_key()),
        };
        let read = self.database.begin_read()?;
        let events = read.open_table(EVENTS)?;
        let mut previous = [0_u8; 32];
        let mut count = 0_u64;
        if signed {
            let rows = events.iter()?.map(|row| row.map(|(_, v)| v.value().to_vec()));
            let rows = rows.collect::<Result<Vec<_>, _>>()?;
            let refs: Vec<&[u8]> = rows.iter().map(Vec::as_slice).collect();
            let span = signing::check_run(&refs, &key, true)?;
            signing::stitch(&[span])?;
            return Ok(refs.len() as u64);
        }
        let signatures = read.open_table(GROUP_SIGNATURES)?;
        for row in events.iter()? {
            let (position, bytes) = row?;
            let entry = signing::parse(bytes.value(), false)?;
            count += 1;
            if entry.sequence != count || entry.previous != previous {
                return Err("entry does not continue its chain".into());
            }
            previous = entry.hash;
            if let Some(signature) = signatures.get(position.value())? {
                let signature = signature.value();
                if signature[64..] != previous {
                    return Err("group signature names another head".into());
                }
                use ed25519_dalek::Verifier as _;
                let signature = ed25519_dalek::Signature::from_bytes(signature[..64].try_into()?);
                key.verify(&previous, &signature)?;
            }
        }
        let tail = events.last()?.map(|(position, _)| position.value());
        if let Some(tail) = tail
            && signatures.get(tail)?.is_none()
        {
            return Err("the newest commit is unsigned".into());
        }
        Ok(count)
    }

    /// Appends `events` after position `last` in one transaction.
    pub fn append(&self, last: u64, events: &[Event]) -> Result<Written, BenchError> {
        let started = Instant::now();
        let mut encoded = (last + 1..)
            .zip(events)
            .map(|(position, event)| encode(&envelope(event, position, self.node)))
            .collect::<Result<Vec<_>, _>>()?;
        let encoded_at = Instant::now();
        let mut group_signature = None;
        match &self.signing {
            Signing::Off => {}
            Signing::Entry(chain) => {
                let mut chain = chain.lock().map_err(|_| "signer poisoned")?;
                for (bytes, _) in &mut encoded {
                    *bytes = chain.sign(bytes);
                }
            }
            Signing::Group(chain) => {
                let mut chain = chain.lock().map_err(|_| "signer poisoned")?;
                for (bytes, _) in &mut encoded {
                    *bytes = chain.link(bytes);
                }
                let mut value = chain.sign_head().to_vec();
                value.extend_from_slice(&chain.previous);
                group_signature = Some(value);
            }
        }
        let signed_at = Instant::now();
        let mut write = self.database.begin_write()?;
        write.set_durability(match self.mode {
            CommitMode::None => Durability::None,
            _ => Durability::Immediate,
        })?;
        write.set_two_phase_commit(matches!(self.mode, CommitMode::TwoPhase));
        write.set_quick_repair(matches!(self.mode, CommitMode::QuickRepair));
        {
            let mut table = write.open_table(EVENTS)?;
            let mut origins = write.open_table(ORIGINS)?;
            let stored = table.last()?.map_or(0, |(position, _)| position.value());
            if stored != last {
                return Err(format!("expected last position {last}, found {stored}").into());
            }
            for (position, (event, origin)) in (last + 1..).zip(&encoded) {
                table.insert(position, event.as_slice())?;
                if origins.insert(origin.as_slice(), position)?.is_some() {
                    return Err("event origin is already durable".into());
                }
            }
            if let Some(signature) = &group_signature {
                let mut signatures = write.open_table(GROUP_SIGNATURES)?;
                signatures.insert(last + encoded.len() as u64, signature.as_slice())?;
            }
            if self.latest {
                let mut latest = write.open_table(LATEST)?;
                for (position, (event, (bytes, _))) in (last + 1..).zip(events.iter().zip(&encoded))
                {
                    latest.insert(
                        (event.item_type.as_str(), event.item_id.as_str()),
                        (position, bytes.as_slice()),
                    )?;
                }
            }
        }
        let inserted_at = Instant::now();
        write.commit()?;
        Ok(Written {
            phases: Phases {
                encode: encoded_at - started,
                sign: signed_at - encoded_at,
                insert: inserted_at - signed_at,
                commit: inserted_at.elapsed(),
            },
            encoded_bytes: encoded.iter().map(|(event, _)| event.len() as u64).sum(),
        })
    }
}
