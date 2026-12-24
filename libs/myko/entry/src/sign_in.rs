//! Sessions: how a person with no node of their own acts through one.
//!
//! A person signs in with an outside provider. The provider signs a token,
//! and its nonce is the hash of what the person signed in for. So a sign-in
//! is evidence that any holder can check, and it says one thing only: this
//! session, or this one change. What it says names the login, so a sign-in
//! stays with the principal it was made for.
//!
//! All of these statements sit under the principal that owns the data. One
//! set serves every thing it owns.

use std::sync::Arc;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    content::{ActsBy, Content, Millis, WallTime},
    hash::Digest,
    id::{ChainId, EntryId, NodeId, PrincipalId, Root},
    key::PublicKey,
    statement::Statement,
    subject::TypeName,
};

/// This account at this provider is this principal. Two providers are two
/// of these statements that name one principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub principal: PrincipalId,
    pub issuer: Arc<str>,
    /// The provider's own id for the account. It is never an address.
    pub subject: Arc<str>,
}

impl Login {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.principal.to_string())
            .text(&self.issuer)
            .text(&self.subject);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            principal: PrincipalId::parse(reader.text("the principal")?)?,
            issuer: reader.text("the issuer")?.into(),
            subject: reader.text("the subject")?.into(),
        })
    }
}

/// What a person signs in for on a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignsInFor {
    /// A session. It ends no later than `longest` after the sign-in.
    Sessions { longest: Millis },
    /// One change. The provider asked for the person no more than `within`
    /// before it issued the token, so a silent sign-in proves nothing. A
    /// voter accepts the proof while that is no longer ago by its own clock.
    Proofs { within: Millis },
}

/// This node serves a page that signs people in at this provider, and the
/// provider knows the page as this client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInPage {
    pub node: NodeId,
    pub issuer: Arc<str>,
    pub client: Arc<str>,
    pub signs_in_for: SignsInFor,
}

impl SignInPage {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.node.to_string())
            .text(&self.issuer)
            .text(&self.client);
        match self.signs_in_for {
            SignsInFor::Sessions { longest } => writer.tag(1).u64(longest.0),
            SignsInFor::Proofs { within } => writer.tag(2).u64(within.0),
        };
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            node: NodeId::parse(reader.text("the node")?)?,
            issuer: reader.text("the issuer")?.into(),
            client: reader.text("the client")?.into(),
            signs_in_for: match reader.tag("what a page signs in for")? {
                1 => SignsInFor::Sessions {
                    longest: Millis(reader.u64("the longest session")?),
                },
                2 => SignsInFor::Proofs {
                    within: Millis(reader.u64("the age of a sign-in")?),
                },
                tag => {
                    return Err(Malformed::UnknownTag {
                        what: "sign-in page",
                        tag,
                    });
                }
            },
        })
    }
}

/// An RSA key a provider signs with. Both numbers are big-endian, with no
/// leading zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuerKey {
    pub id: Arc<str>,
    pub modulus: Arc<[u8]>,
    pub exponent: Arc<[u8]>,
}

/// The keys of a provider, for tokens it issued up to `not_after`.
///
/// The end says how old the keys may be. It is read against the provider's
/// own date in the token, so what was signed before it stays checkable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuerKeys {
    pub issuer: Arc<str>,
    keys: Vec<IssuerKey>,
    pub not_after: WallTime,
}

impl IssuerKeys {
    /// `None` when two keys have one id.
    #[must_use]
    pub fn new(issuer: Arc<str>, mut keys: Vec<IssuerKey>, not_after: WallTime) -> Option<Self> {
        keys.sort_by(|left, right| left.id.cmp(&right.id));
        strictly_ascending(&keys, |key| Arc::clone(&key.id), "one key for each id").ok()?;
        Some(Self {
            issuer,
            keys,
            not_after,
        })
    }

    #[must_use]
    pub fn keys(&self) -> &[IssuerKey] {
        &self.keys
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.issuer)
            .list(&self.keys, |writer, key| {
                writer
                    .text(&key.id)
                    .bytes(&key.modulus)
                    .bytes(&key.exponent);
            })
            .u64(self.not_after.0);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let issuer = reader.text("the issuer")?.into();
        let keys = reader.list("the keys", |reader| {
            let id = reader.text("a key's id")?.into();
            let mut number = |what| match reader.bytes(what)? {
                [] | [0, ..] => Err(Malformed::Invalid("a key's number has no leading zero")),
                number => Ok(number.into()),
            };
            Ok(IssuerKey {
                id,
                modulus: number("a modulus")?,
                exponent: number("an exponent")?,
            })
        })?;
        strictly_ascending(&keys, |key| Arc::clone(&key.id), "keys are ordered by id")?;
        Ok(Self {
            issuer,
            keys,
            not_after: WallTime(reader.u64("the end")?),
        })
    }
}

/// A sign-in, with the statements it is checked against. A holder needs
/// these three and nothing else. It calls nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    pub page: EntryId,
    pub login: EntryId,
    pub keys: EntryId,
    /// The ID token as the provider issued it.
    pub token: Arc<str>,
}

impl SignIn {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.page.to_string())
            .text(&self.login.to_string())
            .text(&self.keys.to_string())
            .text(&self.token);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            page: EntryId::parse(reader.text("the page")?)?,
            login: EntryId::parse(reader.text("the login")?)?,
            keys: EntryId::parse(reader.text("the issuer's keys")?)?,
            token: reader.text("the token")?.into(),
        })
    }

    pub(crate) fn write_proof(proof: Option<&Self>, writer: &mut Writer) {
        match proof {
            Some(proof) => proof.write(writer.tag(1)),
            None => {
                writer.tag(0);
            }
        }
    }

    pub(crate) fn read_proof(reader: &mut Reader<'_>) -> Result<Option<Box<Self>>, Malformed> {
        match reader.tag("the fresh proof")? {
            0 => Ok(None),
            1 => Ok(Some(Box::new(Self::read(reader)?))),
            tag => Err(Malformed::UnknownTag {
                what: "fresh proof",
                tag,
            }),
        }
    }
}

/// One type under one root that a session may write.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Right {
    pub root: Root,
    pub ty: TypeName,
}

/// What a person signs in for: this key acts for them, inside these rights,
/// until this time. The page fixes it before the sign-in, and the token
/// carries its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTerms {
    /// The page the person signs in on.
    pub page: EntryId,
    /// The login the person signs in as.
    pub login: EntryId,
    /// The key the browser made for this session.
    pub key: PublicKey,
    rights: Vec<Right>,
    pub not_after: WallTime,
}

impl SessionTerms {
    #[must_use]
    pub fn new(
        (page, login): (EntryId, EntryId),
        key: PublicKey,
        mut rights: Vec<Right>,
        not_after: WallTime,
    ) -> Self {
        rights.sort();
        rights.dedup();
        Self {
            page,
            login,
            key,
            rights,
            not_after,
        }
    }

    #[must_use]
    pub fn rights(&self) -> &[Right] {
        &self.rights
    }

    /// Whether the session may write `ty` under `root`. The major plays no
    /// part, as in a grant.
    #[must_use]
    pub fn allows(&self, root: &Root, ty: &TypeName) -> bool {
        self.rights
            .iter()
            .any(|right| right.root == *root && right.ty.is_same_type(ty))
    }

    #[must_use]
    pub fn reaches(&self, root: &Root) -> bool {
        self.rights.iter().any(|right| right.root == *root)
    }

    pub fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.page.to_string())
            .text(&self.login.to_string())
            .text(&self.key.to_string())
            .list(&self.rights, |writer, right| {
                writer.text(&right.root.to_string());
                right.ty.write(writer);
            })
            .u64(self.not_after.0);
    }

    /// # Errors
    ///
    /// Refuses terms that are not in their one form.
    pub fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let page = EntryId::parse(reader.text("the page")?)?;
        let login = EntryId::parse(reader.text("the login")?)?;
        let key = PublicKey::parse(reader.text("the session's key")?)?;
        let rights = reader.list("the rights", |reader| {
            Ok(Right {
                root: Root::parse(reader.text("a right's root")?)?,
                ty: TypeName::read(reader)?,
            })
        })?;
        strictly_ascending(&rights, Clone::clone, "rights are ordered")?;
        Ok(Self {
            page,
            login,
            key,
            rights,
            not_after: WallTime(reader.u64("the end")?),
        })
    }

    /// The nonce of the sign-in for these terms. It names the session too:
    /// two statements of the same terms are one session.
    #[must_use]
    pub fn nonce(&self) -> Digest {
        let mut writer = Writer::new("myko/session-terms/2");
        self.write(&mut writer);
        Digest::of("myko/session-nonce/2", &writer.finish())
    }
}

/// A session: the terms, the sign-in for them, and which keys the serving
/// node checked it against. The serving node signs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub terms: SessionTerms,
    pub keys: EntryId,
    pub token: Arc<str>,
}

impl Session {
    #[must_use]
    pub fn sign_in(&self) -> SignIn {
        SignIn {
            page: self.terms.page,
            login: self.terms.login,
            keys: self.keys,
            token: Arc::clone(&self.token),
        }
    }
}

/// A voter of the owner judged the proof in this entry when it arrived, and
/// accepts it. The entry stands on this, and on no date of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofAccepted {
    pub entry: EntryId,
}

/// A statement a person makes through a session. The session key signs the
/// entry, and the proof is the person's own word for this statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Through {
    pub session: EntryId,
    pub proof: Option<Box<SignIn>>,
    pub statement: Statement,
}

impl Content {
    /// The nonce of a fresh proof for this content as the entry after
    /// `before` in `chain`, made on `page` by whoever `login` names. It
    /// covers all the content says but the proof. So a proof is good for one
    /// entry at one place.
    #[must_use]
    pub fn proof_nonce(
        &self,
        (page, login): (&EntryId, &EntryId),
        chain: &ChainId,
        before: Option<&EntryId>,
    ) -> Digest {
        let mut bare = self.clone();
        match &mut bare {
            Self::Through(through) => through.proof = None,
            Self::Change(change) => {
                if let ActsBy::Session { proof, .. } = &mut change.by {
                    *proof = None;
                }
            }
            _ => {}
        }
        let mut writer = Writer::new("myko/proof/2");
        writer
            .text(&page.to_string())
            .text(&login.to_string())
            .text(&chain.to_string());
        match before {
            Some(before) => writer.tag(1).text(&before.to_string()),
            None => writer.tag(0),
        };
        writer.bytes(&bare.encode());
        Digest::of("myko/proof-nonce/2", &writer.finish())
    }
}
