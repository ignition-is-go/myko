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

use std::num::NonZeroU64;

use crate::{
    bytes::{Malformed, Reader, Writer},
    rounds::{seal, unseal},
};

const NAME: &str = "myko/strict-start/1";
const COUNTED: &str = "myko/strict-counted/1";

/// One open of a voter's journal: random bytes, new each time. A count of the
/// starts would not do, since a disk that is put back counts one again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StartId(pub [u8; 16]);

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
