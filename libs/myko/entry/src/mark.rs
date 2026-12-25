//! Which signature of a voter this is.
//!
//! A voter restored from an old copy of its disk forgot what it signed since.
//! It cannot see that by itself. So every signature it makes toward a
//! decision says in which start of the node it was made, and which one of
//! that start it is. Shown one that its journal does not count, the voter
//! knows that it forgot.
//!
//! A signature that is an entry needs no mark. Its number in the chain and
//! the hash of the entry before say the same.
//!
//! The mark tells how many decisions there were, so only voters see it. What
//! is signed is its hash, and a reader of one root holds no more than that.
//! The id of a start is random and only voters are told it, so nobody else
//! finds the count by trying.
//!
//! Two texts that one node signed under one mark prove that it was put back to
//! an older copy of its disk, or that two nodes run with its key. A node never
//! gives a mark twice, and stores it before the signature leaves.

use std::num::NonZeroU64;

use crate::{
    bytes::{Malformed, Reader, Writer, read_option, write_option},
    hash::Digest,
    rounds::{seal, unseal},
};

const NAME: &str = "myko/strict-start/1";
const COUNTED: &str = "myko/strict-counted/1";

/// One open of a voter's journal: random bytes, new each time. A count of the
/// starts would not do, since a disk that is put back counts one again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StartId(pub [u8; 16]);

impl StartId {
    /// Another id, always the same one for this id. A start that drew the id
    /// of an earlier one takes it.
    #[must_use]
    pub fn other(self) -> Self {
        let hashed = Digest::of("myko/start-id-again/1", &self.0);
        let mut other = [0; 16];
        for (byte, hashed) in other.iter_mut().zip(hashed.as_bytes()) {
            *byte = *hashed;
        }
        Self(other)
    }
}

/// The place of a signature among those of its voter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mark {
    pub start: StartId,
    /// Which signature of that start it is, from 1.
    pub count: NonZeroU64,
}

impl Mark {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.bytes(&self.start.0).u64(self.count.get());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            start: StartId(
                reader
                    .bytes("the start of a signature")?
                    .try_into()
                    .map_err(|_| Malformed::Invalid("a start is 16 bytes"))?,
            ),
            count: NonZeroU64::new(reader.u64("the count of a signature")?)
                .ok_or(Malformed::Invalid("signatures are counted from 1"))?,
        })
    }

    /// What a signature covers of this mark.
    fn hash(&self) -> Digest {
        let mut writer = Writer::new("myko/mark/1");
        self.write(&mut writer);
        Digest::of("myko/mark-hash/1", &writer.finish())
    }

    /// The name a node stores the last mark of this start under.
    #[must_use]
    pub fn name(&self) -> Vec<u8> {
        let mut writer = Writer::new(NAME);
        writer.bytes(&self.start.0);
        writer.finish()
    }

    /// Whether [`Mark::name`] gave this name.
    #[must_use]
    pub fn is_name(name: &[u8]) -> bool {
        Reader::new(name, NAME).is_ok()
    }

    /// The bytes a journal stores, which end in their own hash. They say that
    /// this mark and each one below it in its start was given.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(COUNTED);
        self.write(&mut writer);
        seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(unseal(bytes)?, COUNTED)?;
        let mark = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(mark)
    }
}

/// The mark of a signature as its holder has it: the hash that the signature
/// covers, and for a voter the mark itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marked {
    hash: Digest,
    mark: Option<Mark>,
}

impl From<Mark> for Marked {
    fn from(mark: Mark) -> Self {
        Self {
            hash: mark.hash(),
            mark: Some(mark),
        }
    }
}

impl Marked {
    #[must_use]
    pub const fn mark(&self) -> Option<Mark> {
        self.mark
    }

    /// This, as anybody but a voter gets it.
    #[must_use]
    pub const fn sealed(self) -> Self {
        Self { mark: None, ..self }
    }

    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        self.mark.is_none()
    }

    pub(crate) fn write_signed(&self, writer: &mut Writer) {
        writer.text(&self.hash.to_string());
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        self.write_signed(writer);
        write_option(writer, self.mark.as_ref(), Mark::write);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let hash = Digest::parse(reader.text("the hash of a mark")?)?;
        let mark = read_option(reader, "a mark", Mark::read)?;
        if mark.is_some_and(|mark| mark.hash() != hash) {
            return Err(Malformed::Invalid("a mark matches its hash"));
        }
        Ok(Self { hash, mark })
    }
}
