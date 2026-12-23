//! An entry: a signed header and the content its hash covers.

use crate::{
    bytes::{Malformed, Reader, Writer},
    content::{Content, Opened, Salt, Sealed},
    header::{Header, Opens, Place, RootKind, RuleSet, SignedHeader, Starts},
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
        let content_founds = match &opened {
            Opened::Content(Content::FoundPrincipal(_)) => Some(RootKind::Principal),
            Opened::Content(Content::FoundThing(_)) => Some(RootKind::Thing),
            Opened::Content(Content::Change(_) | Content::Receipt(_) | Content::ChangeNodes(_))
            | Opened::UnknownKind(_) => None,
        };
        if founds == content_founds {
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

    #[must_use]
    pub fn sign(self, signer: &impl Signer) -> Entry {
        let signature = signer.sign(&self.bytes);
        self.signed(signature)
    }

    /// Attaches a signature made elsewhere over [`Self::signing_bytes`]. It
    /// is not checked here. A receiver refuses the entry if it does not match.
    #[must_use]
    pub fn signed(self, signature: Signature) -> Entry {
        Entry {
            header: SignedHeader::from_parts(self.header, self.bytes, signature),
            content: self.content,
        }
    }
}

/// A delivery read from bytes, whose signature and content hash are not yet
/// checked. Only [`Self::verify`] turns it into a [`Delivery`].
#[derive(Debug, Clone)]
pub struct Unverified(Delivery);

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
    pub fn verify(self, key: &PublicKey) -> Result<Delivery, Unsound> {
        let header = self.0.header();
        key.verify(header.signed_bytes(), header.signature())
            .map_err(|_| Unsound::BadSignature)?;
        if let Delivery::Full(entry) = &self.0
            && entry.content.hash() != header.fields().content
        {
            return Err(Unsound::ContentMismatch);
        }
        Ok(self.0)
    }
}
