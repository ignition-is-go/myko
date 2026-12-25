//! The header: the part of an entry every holder of its chain receives.
//!
//! A header says where the entry sits in its chain and carries a salted hash
//! of the content. It says nothing about the subject, the type, the writer's
//! node or whom the entry was made for, and it does not hold the content's
//! size. Those are content, which a holder may be refused.

use std::{
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
};

use crate::{
    bytes::{Malformed, Reader, Writer},
    hash::Digest,
    id::{ChainId, EntryId, PrincipalId, Root, ThingId},
    key::{PublicKey, Signature},
};

const HEADER: &str = "myko/entry/1";
const SIGNED: &str = "myko/signed-entry/1";
const FORMAT: u32 = 1;

/// The version of the rules an entry was written under: the entry checks,
/// merge, display and permissions, and the byte form of every signed value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleSet(NonZeroU32);

impl RuleSet {
    /// The only rule set this build applies.
    pub const CURRENT: Self = Self(NonZeroU32::MIN);

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// An entry's number in its chain. The first entry is number 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sequence(NonZeroU64);

impl Sequence {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    #[must_use]
    pub const fn new(number: u64) -> Option<Self> {
        match NonZeroU64::new(number) {
            Some(number) => Some(Self(number)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(number) => Some(Self(number)),
            None => None,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Option<Self> {
        match self.0.get().checked_sub(1) {
            Some(number) => Self::new(number),
            None => None,
        }
    }
}

/// How many times the writer had started when it wrote the entry. A journal
/// keeps the count on disk, so a writer that restarts never reuses one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Starts(pub u32);

/// How long a transient entry lasts without a renewal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    /// Written as 0, which disables the limit.
    Never,
    Millis(NonZeroU64),
}

impl Lifetime {
    const fn encoded(self) -> u64 {
        match self {
            Self::Never => 0,
            Self::Millis(millis) => millis.get(),
        }
    }

    const fn decoded(millis: u64) -> Self {
        match NonZeroU64::new(millis) {
            Some(millis) => Self::Millis(millis),
            None => Self::Never,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    Principal,
    Thing,
}

/// What the first entry of a chain says the chain sits under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opens {
    /// This entry founds its root. The root's id is the hash of this header,
    /// so the header cannot name it.
    Founding(RootKind),
    Under(Root),
}

/// The newest entry of a chain: its number and its id. Two nodes compare
/// heads by id, because equal numbers do not show a fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChainHead {
    pub chain: ChainId,
    pub number: Sequence,
    pub entry: EntryId,
}

impl ChainHead {
    pub(crate) fn write_all(heads: &[Self], writer: &mut Writer) {
        writer.list(heads, |writer, head| head.write(writer));
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.chain.to_string())
            .u64(self.number.get())
            .text(&self.entry.to_string());
    }

    pub(crate) fn read_all(reader: &mut Reader<'_>) -> Result<Vec<Self>, Malformed> {
        reader.list("the heads", Self::read)
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            chain: ChainId::parse(reader.text("a head's chain")?)?,
            number: Sequence::new(reader.u64("a head's number")?)
                .ok_or(Malformed::Invalid("chain numbers start at 1"))?,
            entry: EntryId::parse(reader.text("a head's entry")?)?,
        })
    }
}

/// A link to the entry before this one in the same chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    chain: ChainId,
    number: Sequence,
    previous: EntryId,
}

impl Link {
    /// The link an entry written after `head` carries. `None` only when the
    /// chain has used every number.
    #[must_use]
    pub const fn after(head: &ChainHead) -> Option<Self> {
        match head.number.next() {
            Some(number) => Some(Self {
                chain: head.chain,
                number,
                previous: head.entry,
            }),
            None => None,
        }
    }

    #[must_use]
    pub const fn number(&self) -> Sequence {
        self.number
    }

    #[must_use]
    pub const fn previous(&self) -> EntryId {
        self.previous
    }
}

/// Where an entry sits.
///
/// Only the first entry of a chain names the key and the root. Every later
/// header carries the chain id, which shows neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    First {
        key: PublicKey,
        opens: Opens,
    },
    Next(Link),
    /// A transient entry carries a number and no link. Its order among the
    /// writer's transient entries is its start count, then this counter.
    Transient {
        chain: ChainId,
        counter: u64,
        lifetime: Lifetime,
    },
}

/// A salted hash of an entry's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentHash(pub(crate) Digest);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub rules: RuleSet,
    pub starts: Starts,
    pub place: Place,
    pub content: ContentHash,
}

impl Header {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(HEADER);
        writer.u32(FORMAT).u32(self.rules.get()).u32(self.starts.0);
        match &self.place {
            Place::First { key, opens } => {
                writer.tag(1).text(&key.to_string());
                match opens {
                    Opens::Founding(RootKind::Principal) => writer.tag(1),
                    Opens::Founding(RootKind::Thing) => writer.tag(2),
                    Opens::Under(root) => writer.tag(3).text(&root.to_string()),
                };
            }
            Place::Next(link) => {
                writer
                    .tag(2)
                    .text(&link.chain.to_string())
                    .u64(link.number.get())
                    .text(&link.previous.to_string());
            }
            Place::Transient {
                chain,
                counter,
                lifetime,
            } => {
                writer
                    .tag(3)
                    .text(&chain.to_string())
                    .u64(*counter)
                    .u64(lifetime.encoded());
            }
        }
        writer.text(&self.content.0.to_string());
        writer.finish()
    }

    fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, HEADER)?;
        let format = reader.u32("the format")?;
        if format != FORMAT {
            return Err(Malformed::UnknownFormat(format));
        }
        let rules = NonZeroU32::new(reader.u32("the rule set")?)
            .map(RuleSet)
            .ok_or(Malformed::Invalid("rule set versions start at 1"))?;
        let starts = Starts(reader.u32("the start count")?);
        let place = match reader.tag("the place")? {
            1 => {
                let key = PublicKey::parse(reader.text("the key")?)?;
                let opens = match reader.tag("what the chain opens")? {
                    1 => Opens::Founding(RootKind::Principal),
                    2 => Opens::Founding(RootKind::Thing),
                    3 => Opens::Under(Root::parse(reader.text("the root")?)?),
                    tag => {
                        return Err(Malformed::UnknownTag {
                            what: "chain opening",
                            tag,
                        });
                    }
                };
                Place::First { key, opens }
            }
            2 => {
                let chain = ChainId::parse(reader.text("the chain")?)?;
                let number = Sequence::new(reader.u64("the number")?)
                    .filter(|number| *number > Sequence::FIRST)
                    .ok_or(Malformed::Invalid("a linked entry is numbered 2 or more"))?;
                let previous = EntryId::parse(reader.text("the previous entry")?)?;
                Place::Next(Link {
                    chain,
                    number,
                    previous,
                })
            }
            3 => Place::Transient {
                chain: ChainId::parse(reader.text("the chain")?)?,
                counter: reader.u64("the counter")?,
                lifetime: Lifetime::decoded(reader.u64("the lifetime")?),
            },
            tag => return Err(Malformed::UnknownTag { what: "place", tag }),
        };
        let content = ContentHash(Digest::parse(reader.text("the content hash")?)?);
        reader.finish()?;
        Ok(Self {
            rules,
            starts,
            place,
            content,
        })
    }
}

/// A header with its signature, kept as the bytes that were signed.
///
/// The fields are read once from those bytes and never encoded again, so the
/// id and the signature check always use the bytes as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeader {
    bytes: Arc<[u8]>,
    header: Header,
    signature: Signature,
    id: EntryId,
    chain: ChainId,
    founds: Option<Root>,
}

impl SignedHeader {
    /// Reads a header that arrived as bytes.
    pub(crate) fn new(bytes: Vec<u8>, signature: Signature) -> Result<Self, Malformed> {
        let header = Header::decode(&bytes)?;
        Ok(Self::from_parts(header, bytes, signature))
    }

    /// `bytes` must be `header.encode()`, or what `header` was decoded from.
    pub(crate) fn from_parts(header: Header, bytes: Vec<u8>, signature: Signature) -> Self {
        let (chain, founds) = match &header.place {
            Place::First { key, opens } => match opens {
                Opens::Founding(kind) => {
                    let root = match kind {
                        RootKind::Principal => {
                            Root::Principal(PrincipalId(Digest::of("myko/principal-id/1", &bytes)))
                        }
                        RootKind::Thing => {
                            Root::Thing(ThingId(Digest::of("myko/thing-id/1", &bytes)))
                        }
                    };
                    (ChainId::of(key, &root), Some(root))
                }
                Opens::Under(root) => (ChainId::of(key, root), None),
            },
            Place::Next(link) => (link.chain, None),
            Place::Transient { chain, .. } => (*chain, None),
        };
        let mut wire = Writer::new(SIGNED);
        wire.bytes(&bytes).text(&signature.to_string());
        let id = EntryId(Digest::of("myko/entry-id/1", &wire.finish()));
        Self {
            bytes: bytes.into(),
            header,
            signature,
            id,
            chain,
            founds,
        }
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.bytes(&self.bytes).text(&self.signature.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let bytes = reader.bytes("the header")?.to_vec();
        let signature = Signature::parse(reader.text("the signature")?)?;
        Self::new(bytes, signature)
    }

    #[must_use]
    pub const fn id(&self) -> EntryId {
        self.id
    }

    #[must_use]
    pub const fn chain(&self) -> ChainId {
        self.chain
    }

    #[must_use]
    pub const fn fields(&self) -> &Header {
        &self.header
    }

    #[must_use]
    pub const fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The bytes the signature covers.
    #[must_use]
    pub fn signed_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The root this header founds, when it is a founding.
    #[must_use]
    pub const fn founds(&self) -> Option<Root> {
        self.founds
    }

    /// The key and root of the chain, which only its first header names.
    #[must_use]
    pub const fn opening(&self) -> Option<(PublicKey, Root)> {
        match (&self.header.place, self.founds) {
            (Place::First { key, .. }, Some(root)) => Some((*key, root)),
            (
                Place::First {
                    key,
                    opens: Opens::Under(root),
                },
                None,
            ) => Some((*key, *root)),
            _ => None,
        }
    }

    /// The entry's number in its chain. A transient entry has none.
    #[must_use]
    pub const fn number(&self) -> Option<Sequence> {
        match &self.header.place {
            Place::First { .. } => Some(Sequence::FIRST),
            Place::Next(link) => Some(link.number),
            Place::Transient { .. } => None,
        }
    }

    /// This entry as the head of its chain. A transient entry is never one.
    #[must_use]
    pub const fn head(&self) -> Option<ChainHead> {
        match self.number() {
            Some(number) => Some(ChainHead {
                chain: self.chain,
                number,
                entry: self.id,
            }),
            None => None,
        }
    }
}
