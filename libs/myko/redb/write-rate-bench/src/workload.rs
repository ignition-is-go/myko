//! Synthetic events: a JSON item of a named type with an id, a creation time,
//! a transaction id, and a source id.

use chrono::{DateTime, Utc};
use myko_federation::{
    EventEnvelope, EventId, LogPosition, NodeEvent, NodeId, bytes,
    entry::{Change, EntityRef, Entry, EntryId, MadeFor, Payload, Subject, TypeName},
};
use uuid::Uuid;

const TYPES: u64 = 50;
const POOL_BYTES: usize = 1 << 20;
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789 -";

#[derive(Clone, Copy, Debug)]
pub enum Mix {
    Small,
    Medium,
    Mixed,
    Fixed(usize),
}

impl Mix {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "small" => Ok(Self::Small),
            "medium" => Ok(Self::Medium),
            "mixed" => Ok(Self::Mixed),
            bytes => bytes.parse().map(Self::Fixed).map_err(|_| {
                format!("mix must be small, medium, mixed, or a byte count, got {bytes}")
            }),
        }
    }

    /// Item size in bytes for a uniform draw in `0..100`.
    fn item_bytes(self, percentile: u64) -> usize {
        match self {
            Self::Small => 300,
            Self::Medium => 2_000,
            Self::Mixed => match percentile {
                0 => 100_000,
                1..=10 => 2_000,
                _ => 300,
            },
            Self::Fixed(bytes) => bytes,
        }
    }
}

pub struct Event {
    pub item_type: String,
    pub item_id: String,
    pub item_json: Vec<u8>,
    pub created_at: DateTime<Utc>,
    pub tx: Uuid,
}

pub struct Generator {
    state: u64,
    mix: Mix,
    entities: u64,
    pool: Vec<u8>,
}

impl Generator {
    pub fn new(seed: u64, mix: Mix, entities: u64) -> Self {
        let mut generator = Self {
            state: seed | 1,
            mix,
            entities,
            pool: Vec::new(),
        };
        generator.pool = (0..POOL_BYTES)
            .map(|_| ALPHABET[(generator.random() % 64) as usize])
            .collect();
        generator
    }

    /// SplitMix64.
    fn random(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    pub fn event(&mut self) -> Event {
        let entity = self.random() % self.entities;
        let percentile = self.random() % 100;
        let target = self.mix.item_bytes(percentile);
        let item_type = format!("BenchEntity{:02}", entity % TYPES);
        let item_id =
            Uuid::from_u64_pair(entity.wrapping_mul(0x9e37_79b9_7f4a_7c15), entity).to_string();
        let mut item_json = format!(
            r#"{{"id":"{item_id}","enabled":true,"order":{},"level":{},"text":""#,
            self.random() % 1_000,
            self.random() % 1_000_000
        )
        .into_bytes();
        let text = target.saturating_sub(item_json.len() + 2);
        let start = self.random() as usize % (POOL_BYTES - text);
        item_json.extend_from_slice(&self.pool[start..start + text]);
        item_json.extend_from_slice(br#""}"#);
        Event {
            item_type,
            item_id,
            item_json,
            created_at: Utc::now(),
            tx: Uuid::from_u64_pair(self.random(), self.random()),
        }
    }
}

/// The smallest journal record of the branch that carries one entity change.
pub fn envelope(event: &Event, position: u64, node: NodeId) -> EventEnvelope {
    let position = LogPosition::new(position);
    let origin = EventId::new(node, position);
    EventEnvelope {
        position,
        origin,
        recorded_at: event.created_at,
        event: NodeEvent::EntriesCopied {
            source: node,
            entries: vec![Entry {
                id: EntryId {
                    node,
                    sequence: position,
                    index: 0,
                },
                group: origin,
                height: position.get(),
                made_for: MadeFor::Unrecorded,
                subject: Subject::Entity(EntityRef::new(
                    TypeName::received(event.item_type.as_str()),
                    event.item_id.as_str(),
                )),
                change: Change::Set {
                    payload: Payload::new(event.item_json.as_slice()),
                },
            }],
        },
    }
}

/// Encodes as `RedbJournal::append` does.
pub fn encode(envelope: &EventEnvelope) -> Result<(Vec<u8>, Vec<u8>), serde_json::Error> {
    Ok((
        bytes::compact(|| serde_json::to_vec(envelope))?,
        serde_json::to_vec(&envelope.origin)?,
    ))
}
