//! Statements: the entries that say who may write what.
//!
//! A statement is content like any other. Its issuer is the key of the chain
//! it sits in, its sequence is its number there, and its signature is the
//! entry's own. So a statement holds only its subject, its claim, its start
//! and its end.
//!
//! Each kind has its own kind text, so a node that does not read one stores
//! it and passes it on as written.

use std::sync::Arc;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    content::WallTime,
    header::{ChainHead, Sequence},
    id::{ChainId, EntryId, NodeId, PrincipalId},
    key::PublicKey,
    level::CONTROL,
    sign_in::{IssuerKeys, Login, ProofAccepted, Session, SessionTerms, SignInPage},
    subject::{Subject, TypeName},
};

const NODE_KEY: &str = "myko/node-key/1";
const ACTS_FOR: &str = "myko/acts-for/1";
const LENDING: &str = "myko/lending/1";
const LENDING_ACCEPTED: &str = "myko/lending-accepted/1";
const GRANT: &str = "myko/grant/1";
const REMOVAL: &str = "myko/removal/1";
const LOGIN: &str = "myko/login/1";
const SIGN_IN_PAGE: &str = "myko/sign-in-page/1";
const ISSUER_KEYS: &str = "myko/issuer-keys/1";
const SESSION: &str = "myko/session/2";
const PROOF_ACCEPTED: &str = "myko/proof-accepted/1";

/// Every kind of statement this build reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    NodeKey(NodeKey),
    ActsFor(ActsFor),
    Lending(Lending),
    LendingAccepted(LendingAccepted),
    Grant(Grant),
    Removal(Removal),
    Login(Login),
    SignInPage(SignInPage),
    IssuerKeys(IssuerKeys),
    Session(Session),
    ProofAccepted(ProofAccepted),
}

/// This key signs for this node, and this endpoint reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeKey {
    pub node: NodeId,
    pub key: PublicKey,
    /// The endpoint id as the transport writes it. Nothing here reads it.
    pub endpoint: Option<Arc<str>>,
}

/// This node acts for this principal. It is the principal's own statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActsFor {
    pub node: NodeId,
    pub principal: PrincipalId,
    /// The first moment the statement is valid. `None` is no start.
    pub not_before: Option<WallTime>,
    /// The last moment the statement is valid. `None` is no end.
    pub not_after: Option<WallTime>,
}

/// The lender's half of a lent node: this principal offers its node to act
/// for the borrower. The node acts for nobody until the borrower accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lending {
    pub lender: PrincipalId,
    pub node: NodeId,
    pub borrower: PrincipalId,
    pub not_before: Option<WallTime>,
    pub not_after: Option<WallTime>,
}

/// The borrower's half of a lent node: the borrower accepts the lending this
/// names. Only the borrower's own nodes can write it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LendingAccepted {
    pub lending: EntryId,
}

/// Who holds a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Holder {
    /// A principal. A node uses the grant by acting for that principal.
    Principal(PrincipalId),
    /// One node, under its own key: a standing grant. The node acts for the
    /// grant's owner inside the grant and no further.
    Node(NodeId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Access {
    Read,
    /// Writing, and reading as well.
    Write,
}

impl Access {
    /// Whether a holder of this access may do `wanted`.
    #[must_use]
    pub const fn allows(self, wanted: Self) -> bool {
        matches!((self, wanted), (Self::Write, _) | (Self::Read, Self::Read))
    }
}

/// What a grant covers under the root it sits in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// Every entity under the root. An edge is covered only by a grant of
    /// its type, so a grant on a root reaches into no other thing.
    Root,
    /// Every entity or edge of one type.
    Type(TypeName),
    /// One entity or one edge of one type, and nothing under it.
    Subject { ty: TypeName, subject: Subject },
}

impl Scope {
    /// Whether this covers a change of `ty` and `subject`. The major each
    /// type is named at plays no part, so a grant holds on when a level
    /// rises.
    #[must_use]
    pub fn covers(&self, ty: &TypeName, subject: &Subject) -> bool {
        match self {
            Self::Root => matches!(subject, Subject::Entity(_)),
            Self::Type(covered) => covered.is_same_type(ty),
            Self::Subject {
                ty: covered,
                subject: one,
            } => covered.is_same_type(ty) && one.is_same_subject(subject),
        }
    }
}

impl Scope {
    pub(crate) fn write(&self, writer: &mut Writer) {
        match self {
            Self::Root => {
                writer.tag(1);
            }
            Self::Type(ty) => {
                writer.tag(2);
                ty.write(writer);
            }
            Self::Subject { ty, subject } => {
                writer.tag(3);
                ty.write(writer);
                subject.write(writer);
            }
        }
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        match reader.tag("the scope")? {
            1 => Ok(Self::Root),
            2 => Ok(Self::Type(TypeName::read(reader)?)),
            3 => Ok(Self::Subject {
                ty: TypeName::read(reader)?,
                subject: Subject::read(reader)?,
            }),
            tag => Err(Malformed::UnknownTag { what: "scope", tag }),
        }
    }
}

/// This holder may read or write this much of the root the grant sits under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub holder: Holder,
    pub access: Access,
    pub scope: Scope,
    pub not_before: Option<WallTime>,
    pub not_after: Option<WallTime>,
}

impl Grant {
    /// Whether this lets its holder do what is `wanted`.
    ///
    /// A control type decides who decides. So a grant to write a whole root
    /// does not reach one, and only a grant that names the type does.
    #[must_use]
    pub fn allows(&self, wanted: Access, ty: &TypeName, subject: &Subject) -> bool {
        let reaches =
            wanted == Access::Read || self.scope != Scope::Root || &*ty.package != CONTROL;
        self.access.allows(wanted) && reaches && self.scope.covers(ty, subject)
    }

    /// Whether this lets its holder do what is `wanted` with something of
    /// `ty`. It may still not be with all of it.
    #[must_use]
    pub fn reaches(&self, wanted: Access, ty: &TypeName) -> bool {
        self.access.allows(wanted)
            && match &self.scope {
                Scope::Root => wanted == Access::Read || &*ty.package != CONTROL,
                Scope::Type(covered) | Scope::Subject { ty: covered, .. } => {
                    covered.is_same_type(ty)
                }
            }
    }
}

/// What a removal takes away.
///
/// A later kind of removal is a new tag here, with fields of its own after
/// the tag. The bytes of the kinds that exist do not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    /// An earlier statement is withdrawn.
    Statement(EntryId),
}

/// An earlier statement is withdrawn. For each chain it names, the head is
/// the last entry still accepted under that statement. In a chain it does
/// not name, no entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub removes: Removed,
    last: Vec<ChainHead>,
}

impl Removal {
    /// `None` when two heads name one chain.
    #[must_use]
    pub fn new(removes: Removed, mut last: Vec<ChainHead>) -> Option<Self> {
        last.sort();
        strictly_ascending(&last, |head| head.chain, "one last entry for each chain").ok()?;
        Some(Self { removes, last })
    }

    /// The last entry still accepted, for each chain the removal names.
    #[must_use]
    pub fn last(&self) -> &[ChainHead] {
        &self.last
    }

    /// The last entry still accepted in `chain`. `None` when no entry is.
    #[must_use]
    pub fn last_in(&self, chain: &ChainId) -> Option<&ChainHead> {
        // NOTE(ts): in order of chain, by `Removal::new` and its reader.
        let at = self.last.binary_search_by_key(chain, |head| head.chain);
        at.ok().and_then(|at| self.last.get(at))
    }
}

/// When a statement is valid: from its start through its end, both
/// included. `None` is no bound on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    pub not_before: Option<WallTime>,
    pub not_after: Option<WallTime>,
}

impl Span {
    /// A statement with no start and no end.
    pub const ALWAYS: Self = Self {
        not_before: None,
        not_after: None,
    };

    #[must_use]
    pub const fn is_bounded(&self) -> bool {
        self.not_before.is_some() || self.not_after.is_some()
    }

    /// Whether `time` is before the start.
    #[must_use]
    pub fn is_early(&self, time: WallTime) -> bool {
        self.not_before.is_some_and(|start| time < start)
    }

    /// Whether `time` is after the end.
    #[must_use]
    pub fn is_late(&self, time: WallTime) -> bool {
        self.not_after.is_some_and(|end| time > end)
    }

    fn write(self, writer: &mut Writer) {
        for bound in [self.not_before, self.not_after] {
            match bound {
                Some(time) => writer.tag(1).u64(time.0),
                None => writer.tag(0),
            };
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let mut bound = |what: &'static str, field: &'static str| match reader.tag(field)? {
            0 => Ok(None),
            1 => Ok(Some(WallTime(reader.u64(field)?))),
            tag => Err(Malformed::UnknownTag { what, tag }),
        };
        let span = Self {
            not_before: bound("start", "the start")?,
            not_after: bound("end", "the end")?,
        };
        // NOTE(ts): a span that ends before it starts says nothing, so it
        // has no byte form.
        match (span.not_before, span.not_after) {
            (Some(start), Some(end)) if start > end => Err(Malformed::Invalid(
                "a statement starts no later than it ends",
            )),
            _ => Ok(span),
        }
    }
}

/// A statement of `kind` that says nothing but which entry it is about.
fn about(kind: &str, entry: &EntryId) -> Vec<u8> {
    let mut writer = Writer::new(kind);
    writer.text(&entry.to_string());
    writer.finish()
}

impl Statement {
    /// When the statement is valid. A kind with no start and no end is
    /// always valid.
    #[must_use]
    pub const fn span(&self) -> Span {
        let (not_before, not_after) = match self {
            Self::ActsFor(acts) => (acts.not_before, acts.not_after),
            Self::Lending(lending) => (lending.not_before, lending.not_after),
            Self::Grant(grant) => (grant.not_before, grant.not_after),
            Self::Session(session) => (None, Some(session.terms.not_after)),
            // NOTE(ts): the end of a provider's keys is read against the
            // date of a token, and never against that of an entry.
            Self::NodeKey(_)
            | Self::LendingAccepted(_)
            | Self::Removal(_)
            | Self::Login(_)
            | Self::SignInPage(_)
            | Self::IssuerKeys(_)
            | Self::ProofAccepted(_) => (None, None),
        };
        Span {
            not_before,
            not_after,
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        match self {
            Self::NodeKey(stated) => {
                let mut writer = Writer::new(NODE_KEY);
                writer
                    .text(&stated.node.to_string())
                    .text(&stated.key.to_string());
                match &stated.endpoint {
                    Some(endpoint) => writer.tag(1).text(endpoint),
                    None => writer.tag(0),
                };
                writer.finish()
            }
            Self::ActsFor(acts) => {
                let mut writer = Writer::new(ACTS_FOR);
                writer
                    .text(&acts.node.to_string())
                    .text(&acts.principal.to_string());
                self.span().write(&mut writer);
                writer.finish()
            }
            Self::Lending(lending) => {
                let mut writer = Writer::new(LENDING);
                writer
                    .text(&lending.lender.to_string())
                    .text(&lending.node.to_string())
                    .text(&lending.borrower.to_string());
                self.span().write(&mut writer);
                writer.finish()
            }
            Self::LendingAccepted(accepted) => about(LENDING_ACCEPTED, &accepted.lending),
            Self::Grant(grant) => {
                let mut writer = Writer::new(GRANT);
                match &grant.holder {
                    Holder::Principal(principal) => writer.tag(1).text(&principal.to_string()),
                    Holder::Node(node) => writer.tag(2).text(&node.to_string()),
                };
                writer.tag(match grant.access {
                    Access::Read => 1,
                    Access::Write => 2,
                });
                grant.scope.write(&mut writer);
                self.span().write(&mut writer);
                writer.finish()
            }
            Self::Removal(removal) => {
                let mut writer = Writer::new(REMOVAL);
                match &removal.removes {
                    Removed::Statement(statement) => writer.tag(1).text(&statement.to_string()),
                };
                writer.list(&removal.last, |writer, head| {
                    writer
                        .text(&head.chain.to_string())
                        .u64(head.number.get())
                        .text(&head.entry.to_string());
                });
                writer.finish()
            }
            Self::Login(login) => {
                let mut writer = Writer::new(LOGIN);
                login.write(&mut writer);
                writer.finish()
            }
            Self::SignInPage(page) => {
                let mut writer = Writer::new(SIGN_IN_PAGE);
                page.write(&mut writer);
                writer.finish()
            }
            Self::IssuerKeys(keys) => {
                let mut writer = Writer::new(ISSUER_KEYS);
                keys.write(&mut writer);
                writer.finish()
            }
            Self::Session(session) => {
                let mut writer = Writer::new(SESSION);
                session.terms.write(&mut writer);
                writer.text(&session.keys.to_string()).text(&session.token);
                writer.finish()
            }
            Self::ProofAccepted(accepted) => about(PROOF_ACCEPTED, &accepted.entry),
        }
    }

    /// Whether `kind` is a statement this build reads.
    pub(crate) fn is_kind(kind: &str) -> bool {
        [
            NODE_KEY,
            ACTS_FOR,
            LENDING,
            LENDING_ACCEPTED,
            GRANT,
            REMOVAL,
            LOGIN,
            SIGN_IN_PAGE,
            ISSUER_KEYS,
            SESSION,
            PROOF_ACCEPTED,
        ]
        .contains(&kind)
    }

    /// Reads the fields of a statement of `kind`. `None` when `kind` is not
    /// a statement this build reads.
    pub(crate) fn read(kind: &str, reader: &mut Reader<'_>) -> Result<Option<Self>, Malformed> {
        Ok(Some(match kind {
            NODE_KEY => Self::NodeKey(NodeKey {
                node: NodeId::parse(reader.text("the node")?)?,
                key: PublicKey::parse(reader.text("the key")?)?,
                endpoint: match reader.tag("the endpoint")? {
                    0 => None,
                    1 => Some(reader.text("the endpoint")?.into()),
                    tag => {
                        return Err(Malformed::UnknownTag {
                            what: "endpoint",
                            tag,
                        });
                    }
                },
            }),
            ACTS_FOR => {
                let node = NodeId::parse(reader.text("the node")?)?;
                let principal = PrincipalId::parse(reader.text("the principal")?)?;
                let span = Span::read(reader)?;
                Self::ActsFor(ActsFor {
                    node,
                    principal,
                    not_before: span.not_before,
                    not_after: span.not_after,
                })
            }
            LENDING => {
                let lender = PrincipalId::parse(reader.text("the lender")?)?;
                let node = NodeId::parse(reader.text("the node")?)?;
                let borrower = PrincipalId::parse(reader.text("the borrower")?)?;
                let span = Span::read(reader)?;
                Self::Lending(Lending {
                    lender,
                    node,
                    borrower,
                    not_before: span.not_before,
                    not_after: span.not_after,
                })
            }
            LENDING_ACCEPTED => Self::LendingAccepted(LendingAccepted {
                lending: EntryId::parse(reader.text("the lending")?)?,
            }),
            GRANT => Self::read_grant(reader)?,
            REMOVAL => Self::read_removal(reader)?,
            LOGIN => Self::Login(Login::read(reader)?),
            SIGN_IN_PAGE => Self::SignInPage(SignInPage::read(reader)?),
            ISSUER_KEYS => Self::IssuerKeys(IssuerKeys::read(reader)?),
            SESSION => Self::Session(Session {
                terms: SessionTerms::read(reader)?,
                keys: EntryId::parse(reader.text("the issuer's keys")?)?,
                token: reader.text("the token")?.into(),
            }),
            PROOF_ACCEPTED => Self::ProofAccepted(ProofAccepted {
                entry: EntryId::parse(reader.text("the entry")?)?,
            }),
            _ => return Ok(None),
        }))
    }

    fn read_grant(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let holder = match reader.tag("the holder")? {
            1 => Holder::Principal(PrincipalId::parse(reader.text("the holder")?)?),
            2 => Holder::Node(NodeId::parse(reader.text("the holder")?)?),
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "holder",
                    tag,
                });
            }
        };
        let access = match reader.tag("the access")? {
            1 => Access::Read,
            2 => Access::Write,
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "access",
                    tag,
                });
            }
        };
        let scope = Scope::read(reader)?;
        let span = Span::read(reader)?;
        Ok(Self::Grant(Grant {
            holder,
            access,
            scope,
            not_before: span.not_before,
            not_after: span.not_after,
        }))
    }

    fn read_removal(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let removes = match reader.tag("what is removed")? {
            1 => Removed::Statement(EntryId::parse(reader.text("the statement")?)?),
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "removal",
                    tag,
                });
            }
        };
        let last = reader.list("the last entries", |reader| {
            Ok(ChainHead {
                chain: ChainId::parse(reader.text("a last entry's chain")?)?,
                number: Sequence::new(reader.u64("a last entry's number")?)
                    .ok_or(Malformed::Invalid("chain numbers start at 1"))?,
                entry: EntryId::parse(reader.text("a last entry")?)?,
            })
        })?;
        strictly_ascending(
            &last,
            |head| head.chain,
            "last entries are ordered by chain",
        )?;
        Ok(Self::Removal(Removal { removes, last }))
    }
}
