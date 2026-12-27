//! An entry: a signed header and the content its hash covers.

use crate::{
    bytes::{Malformed, Reader, Writer},
    content::{Content, Opened, Salt, Sealed},
    header::{Header, Lifetime, Opens, Place, RuleSet, Sequence, SignedHeader, Starts},
    key::{PublicKey, Signature, Signer},
};

const DELIVERY: &str = "myko/delivery/1";

/// A header and its content. The content matches the header's hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    header: SignedHeader,
    content: Sealed,
}

impl Entry {
    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        &self.header
    }

    #[must_use]
    pub const fn content(&self) -> &Sealed {
        &self.content
    }

    /// Reads the content, and checks that it is a kind its place allows.
    ///
    /// # Errors
    ///
    /// Refuses malformed content, a founding place with other content, and a
    /// founding anywhere but the first entry of its founder's chain.
    pub fn open(&self) -> Result<Opened, Malformed> {
        let opened = self.content.open()?;
        let founds = match &self.header.fields().place {
            Place::First {
                opens: Opens::Founding(kind),
                ..
            } => Some(*kind),
            _ => None,
        };
        if self.content.may_found(founds) {
            Ok(opened)
        } else {
            Err(Malformed::Invalid(
                "a founding is the content of a founding place and of no other",
            ))
        }
    }
}

/// An entry as one node hands it to another: whole, or as its header alone
/// when the receiver may not read the content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Full(Entry),
    Withheld(SignedHeader),
}

impl Delivery {
    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        match self {
            Self::Full(entry) => &entry.header,
            Self::Withheld(header) => header,
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(DELIVERY);
        match self {
            Self::Full(entry) => {
                writer.tag(1);
                entry.header.write(&mut writer);
                entry.content.write(&mut writer);
            }
            Self::Withheld(header) => {
                writer.tag(2);
                header.write(&mut writer);
            }
        }
        writer.finish()
    }
}

/// An entry that is built and not yet signed.
pub struct Unsigned {
    header: Header,
    bytes: Vec<u8>,
    content: Sealed,
}

impl Unsigned {
    #[must_use]
    pub fn new(
        rules: RuleSet,
        starts: Starts,
        place: Place,
        content: &Content,
        salt: Salt,
    ) -> Self {
        let content = Sealed::seal(content, salt);
        let header = Header {
            rules,
            starts,
            place,
            content: content.hash(),
        };
        Self {
            bytes: header.encode(),
            header,
            content,
        }
    }

    /// The bytes a signature covers: one header.
    #[must_use]
    pub fn signing_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Signs with `signer`. The entry is not trusted for that: it becomes a
    /// [`Verified`] only through [`Unverified::verify`], as a received one
    /// does. [`Self::sign_own`] is for a node's own.
    #[must_use]
    pub fn sign(self, signer: &impl Signer) -> Entry {
        let signature = signer.sign(&self.bytes);
        self.attach(signature)
    }

    /// Signs an entry of this process's own, and trusts it without checking
    /// the signature that was made just now. The content hash was made here
    /// too. The caller has seen a signature of `signer` match before, so it
    /// knows that the signer signs with the key it names.
    ///
    /// Only an entry that [`Self::new`] built here has this way. An
    /// [`Unsigned`] is not read from bytes, and is not made of an entry that a
    /// disk or another node gave:
    ///
    /// ```compile_fail
    /// # use myko_entry::{Entry, Keypair, Verified};
    /// fn trust(received: Entry, key: &Keypair) -> Verified {
    ///     received.sign_own(key)
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// # use myko_entry::{Entry, Unsigned};
    /// fn unsign(received: Entry) -> Unsigned {
    ///     Unsigned::from(received)
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// # use myko_entry::{Delivery, Unverified, Keypair, Verified};
    /// fn trust(received: Unverified, key: &Keypair) -> Verified {
    ///     received.sign_own(key)
    /// }
    /// ```
    ///
    /// ```
    /// # use myko_entry::{Keypair, Unsigned, Verified};
    /// fn own(built: Unsigned, key: &Keypair) -> Verified {
    ///     built.sign_own(key)
    /// }
    /// ```
    #[must_use]
    pub fn sign_own(self, signer: &impl Signer) -> Verified {
        Verified {
            key: signer.public(),
            delivery: Delivery::Full(self.sign(signer)),
        }
    }

    /// Attaches a signature made elsewhere over [`Self::signing_bytes`], and
    /// checks it against `key`.
    ///
    /// # Errors
    ///
    /// Refuses a signature that does not match `key` and the header.
    pub fn signed(self, key: &PublicKey, signature: Signature) -> Result<Entry, Unsound> {
        key.verify(&self.bytes, &signature)
            .map_err(|_| Unsound::BadSignature)?;
        Ok(self.attach(signature))
    }

    fn attach(self, signature: Signature) -> Entry {
        Entry {
            header: SignedHeader::from_parts(self.header, self.bytes, signature),
            content: self.content,
        }
    }
}

/// A delivery whose signature and content hash are not yet checked: read from
/// bytes, or built in memory. Only [`Self::verify`] turns it into a
/// [`Verified`].
#[derive(Debug, Clone)]
pub struct Unverified(Delivery);

impl From<Delivery> for Unverified {
    fn from(delivery: Delivery) -> Self {
        Self(delivery)
    }
}

/// A delivery whose signature matched `key` and whose content matched its
/// header's hash. [`Unverified::verify`] makes one of anything, and
/// [`Unsigned::sign_own`] of what this process built and signed itself.
///
/// ```compile_fail
/// # use myko_entry::{Delivery, Verified};
/// fn trust(delivery: Delivery) -> Verified {
///     Verified { delivery, key: todo!() }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    delivery: Delivery,
    key: PublicKey,
}

/// A verified delivery, split by what its place says about keeping it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed {
    /// Numbered in its chain. A journal keeps it.
    Durable(Durable),
    /// A number and no link. It is held in memory for its lifetime and never
    /// journaled.
    Transient(Transient),
}

/// A verified delivery with a number in its chain: the only thing a journal
/// record holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Durable {
    delivery: Delivery,
    number: Sequence,
}

/// A verified transient delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transient {
    delivery: Delivery,
    key: PublicKey,
    counter: u64,
    lifetime: Lifetime,
}

impl Verified {
    #[must_use]
    pub const fn delivery(&self) -> &Delivery {
        &self.delivery
    }

    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        self.delivery.header()
    }

    /// The key the signature is of.
    #[must_use]
    pub const fn key(&self) -> PublicKey {
        self.key
    }

    #[must_use]
    pub fn placed(self) -> Placed {
        let Self { delivery, key } = self;
        match delivery.header().fields().place {
            Place::First { .. } => Placed::Durable(Durable {
                delivery,
                number: Sequence::FIRST,
            }),
            Place::Next(link) => Placed::Durable(Durable {
                delivery,
                number: link.number(),
            }),
            Place::Transient {
                counter, lifetime, ..
            } => Placed::Transient(Transient {
                delivery,
                key,
                counter,
                lifetime,
            }),
        }
    }
}

impl Durable {
    #[must_use]
    pub const fn delivery(&self) -> &Delivery {
        &self.delivery
    }

    /// The same entry without its content.
    #[must_use]
    pub fn withheld(self) -> Self {
        Self {
            delivery: Delivery::Withheld(self.header().clone()),
            number: self.number,
        }
    }

    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        self.delivery.header()
    }

    #[must_use]
    pub const fn number(&self) -> Sequence {
        self.number
    }

    /// The delivery with its content left out.
    #[must_use]
    pub fn withhold(self) -> Self {
        let header = match self.delivery {
            Delivery::Full(entry) => entry.header().clone(),
            Delivery::Withheld(header) => header,
        };
        Self {
            delivery: Delivery::Withheld(header),
            number: self.number,
        }
    }
}

impl Durable {
    /// The bytes a journal stores for this delivery: the delivery's own
    /// encoding and nothing beside it. Read them back only with
    /// [`crate::stored::read_own_committed`], under the entry id.
    #[must_use]
    pub fn stored_bytes(&self) -> Vec<u8> {
        self.delivery.encode()
    }
}

/// Reading back what a journal itself committed.
pub mod stored {
    use super::{Delivery, Durable, Unverified};
    use crate::{bytes::Malformed, id::EntryId};

    /// Why stored bytes were not read back.
    #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
    pub enum StoredRefused {
        #[error("the stored bytes are not a delivery: {0}")]
        Malformed(#[from] Malformed),
        /// The bytes are a delivery, but not the entry with the id they were
        /// stored under, or its content does not match its header. For a
        /// journal this means its disk was damaged.
        #[error("the stored bytes are not the entry with this id")]
        NotThisEntry,
        #[error("a journal stores no transient entry")]
        Transient,
    }

    /// Rebuilds a [`Durable`] from [`Durable::stored_bytes`] without checking
    /// the signature again.
    ///
    /// For `Journal` implementations reading back their own committed bytes.
    /// The caller guarantees only that `expected` is an id this journal
    /// committed after verifying the entry. The id is a hash over the whole
    /// signed header, signature included, so bytes whose header hashes to
    /// `expected` and whose content matches that header are the entry that
    /// was verified. Bytes from a peer go through [`Unverified::verify`].
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not a delivery in its one form, bytes that are
    /// not the entry with id `expected` ([`StoredRefused::NotThisEntry`]),
    /// and a transient delivery, which a journal never stores.
    pub fn read_own_committed(expected: &EntryId, bytes: &[u8]) -> Result<Durable, StoredRefused> {
        let Unverified(delivery) = Unverified::decode(bytes)?;
        let header = delivery.header();
        if header.id() != *expected {
            return Err(StoredRefused::NotThisEntry);
        }
        if let Delivery::Full(entry) = &delivery
            && entry.content.hash() != header.fields().content
        {
            return Err(StoredRefused::NotThisEntry);
        }
        let number = header.number().ok_or(StoredRefused::Transient)?;
        Ok(Durable { delivery, number })
    }
}

impl Transient {
    #[must_use]
    pub const fn delivery(&self) -> &Delivery {
        &self.delivery
    }

    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        self.delivery.header()
    }

    #[must_use]
    pub const fn key(&self) -> PublicKey {
        self.key
    }

    #[must_use]
    pub const fn counter(&self) -> u64 {
        self.counter
    }

    #[must_use]
    pub const fn lifetime(&self) -> Lifetime {
        self.lifetime
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unsound {
    #[error("the signature does not match the chain's key")]
    BadSignature,
    #[error("the content does not match the header's hash")]
    ContentMismatch,
}

impl Unverified {
    /// # Errors
    ///
    /// Refuses bytes that are not a delivery in its one form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, DELIVERY)?;
        let delivery = match reader.tag("the delivery")? {
            1 => Delivery::Full(Entry {
                header: SignedHeader::read(&mut reader)?,
                content: Sealed::read(&mut reader)?,
            }),
            2 => Delivery::Withheld(SignedHeader::read(&mut reader)?),
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "delivery",
                    tag,
                });
            }
        };
        reader.finish()?;
        Ok(Self(delivery))
    }

    /// The header as claimed. Use it to find the chain's key, and for nothing
    /// that trusts the entry.
    /// Whether it carries the content, and not the header alone.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        matches!(self.0, Delivery::Full(_))
    }

    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        self.0.header()
    }

    /// Checks the signature against the key of the entry's chain, and the
    /// content against the header's hash.
    ///
    /// # Errors
    ///
    /// Refuses a signature that does not match and content that does not.
    pub fn verify(self, key: &PublicKey) -> Result<Verified, Unsound> {
        let header = self.0.header();
        key.verify(header.signed_bytes(), header.signature())
            .map_err(|_| Unsound::BadSignature)?;
        if let Delivery::Full(entry) = &self.0
            && entry.content.hash() != header.fields().content
        {
            return Err(Unsound::ContentMismatch);
        }
        Ok(Verified {
            delivery: self.0,
            key: *key,
        })
    }
}
