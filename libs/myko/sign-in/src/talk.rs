//! What a page and the node that serves it say to each other.
//!
//! The node opens with a random challenge. Everything the page says after
//! that is signed with the session's key, over the node's id, the challenge
//! and a number that only grows. So a copy of a message is worth nothing at
//! another node, on another connection or a second time.
//!
//! A page that keeps no key signs in for one connection instead, and may
//! only read. See [`read_only`].

use std::sync::Arc;

use myko_entry::{
    Digest, EntryId, Login, Malformed, Millis, NodeId, PrincipalId, PublicKey, Reader, Session,
    SessionTerms, SignInPage, Signature, SignsInFor, Statement, WallTime, Writer,
};

use crate::token::{BadToken, Claims, check, unexpected_claim};

const WELCOME: &str = "myko/page-welcome/1";
const SAID: &str = "myko/page-said/1";
const SIGNED: &str = "myko/page-signed/1";

/// The first thing a node says on a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub node: NodeId,
    /// Random bytes that the node never used before.
    pub challenge: [u8; 32],
}

impl Welcome {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new(WELCOME);
        self.write(&mut writer);
        writer.finish()
    }

    /// # Errors
    ///
    /// Refuses bytes that are not a welcome.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes, WELCOME)?;
        let welcome = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(welcome)
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.node.to_string()).bytes(&self.challenge);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            node: NodeId::parse(reader.text("the node")?)?,
            challenge: reader
                .bytes("the challenge")?
                .try_into()
                .map_err(|_| Malformed::Invalid("a challenge is 32 bytes"))?,
        })
    }

    /// The nonce of a sign-in on `page` that lets this one connection read.
    #[must_use]
    pub fn nonce(&self, page: &EntryId) -> Digest {
        let mut writer = Writer::new("myko/connection-terms/1");
        self.write(&mut writer);
        writer.text(&page.to_string());
        Digest::of("myko/connection-nonce/1", &writer.finish())
    }
}

/// What a page says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// The person signed in for these terms. The key in the terms signs it.
    Begin {
        terms: SessionTerms,
        token: Arc<str>,
    },
    /// A request under a session that has begun. The session's key signs it.
    Ask { session: EntryId, body: Vec<u8> },
}

/// A message that waits for its signature. A key that never leaves the
/// browser's own store signs apart from this code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsigned(Vec<u8>);

impl Unsigned {
    #[must_use]
    pub fn signing_bytes(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub fn signed(&self, signature: &Signature) -> Vec<u8> {
        let mut writer = Writer::new(SIGNED);
        writer.bytes(&self.0).text(&signature.to_string());
        writer.finish()
    }
}

/// The page's end of a connection.
#[derive(Debug, Clone)]
pub struct Page {
    welcome: Welcome,
    said: u64,
}

impl Page {
    #[must_use]
    pub const fn new(welcome: Welcome) -> Self {
        Self { welcome, said: 0 }
    }

    pub fn say(&mut self, said: &Said) -> Unsigned {
        self.said = self.said.saturating_add(1);
        let mut writer = Writer::new(SAID);
        self.welcome.write(&mut writer);
        writer.u64(self.said);
        match said {
            Said::Begin { terms, token } => {
                writer.tag(1);
                terms.write(&mut writer);
                writer.text(token);
            }
            Said::Ask { session, body } => {
                writer.tag(2).text(&session.to_string()).bytes(body);
            }
        }
        Unsigned(writer.finish())
    }
}

/// Why a node does not act on what a page said.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unheard {
    #[error("malformed: {0}")]
    Malformed(#[from] Malformed),
    #[error("it was said to another node or on another connection")]
    Elsewhere,
    #[error("it was said before")]
    Repeated,
    #[error("the session does not hold now")]
    NoSession,
    #[error("the session's key did not sign it")]
    Signature,
}

/// The node's end of a connection.
#[derive(Debug, Clone)]
pub struct Connection {
    welcome: Welcome,
    heard: u64,
}

impl Connection {
    #[must_use]
    pub const fn new(welcome: Welcome) -> Self {
        Self { welcome, heard: 0 }
    }

    #[must_use]
    pub const fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Reads one message. `key_of` answers with the key of a session that
    /// holds at this moment, so an ended session is heard no more.
    ///
    /// # Errors
    ///
    /// Says why the message is not acted on. Nothing changes then.
    pub fn hear(
        &mut self,
        bytes: &[u8],
        key_of: impl FnOnce(&EntryId) -> Option<PublicKey>,
    ) -> Result<Said, Unheard> {
        let mut outer = Reader::new(bytes, SIGNED)?;
        let signed = outer.bytes("what was said")?;
        let signature = Signature::parse(outer.text("the signature")?)?;
        outer.finish()?;
        let mut reader = Reader::new(signed, SAID)?;
        let welcome = Welcome::read(&mut reader)?;
        let number = reader.u64("the message's number")?;
        let said = match reader.tag("what was said")? {
            1 => Said::Begin {
                terms: SessionTerms::read(&mut reader)?,
                token: reader.text("the token")?.into(),
            },
            2 => Said::Ask {
                session: EntryId::parse(reader.text("the session")?)?,
                body: reader.bytes("the request")?.to_vec(),
            },
            tag => return Err(Malformed::UnknownTag { what: "said", tag }.into()),
        };
        reader.finish()?;
        if welcome != self.welcome {
            return Err(Unheard::Elsewhere);
        }
        if number <= self.heard {
            return Err(Unheard::Repeated);
        }
        let key = match &said {
            Said::Begin { terms, .. } => terms.key,
            Said::Ask { session, .. } => key_of(session).ok_or(Unheard::NoSession)?,
        };
        key.verify(signed, &signature)
            .map_err(|_| Unheard::Signature)?;
        self.heard = number;
        Ok(said)
    }
}

/// Why a sign-in starts nothing at this node.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotBegun {
    #[error("this node serves no such page")]
    NoPage,
    #[error("this node holds no keys of the provider that are young enough")]
    NoKeys,
    #[error("{0}")]
    Token(#[from] BadToken),
    #[error("the token has expired, or is dated ahead of this node's clock")]
    OutOfTime,
    /// The account is genuine and nobody here. An owner can state whose it is.
    #[error("the owner knows nobody by this account")]
    NobodyByIt { issuer: Arc<str>, subject: String },
    #[error("the owner says that the account is more than one person")]
    SeveralByIt,
    #[error("the terms name another login than the one of this account")]
    AnotherLogin,
    /// The page asks for `openid` alone, and the provider adds this anyway.
    #[error(
        "the token says more than a sign-in needs: turn off {claim} for this page at the provider"
    )]
    UnexpectedClaim { claim: String },
    #[error("the session would last longer than the page allows, or is over")]
    TooLong,
}

struct Known {
    person: PrincipalId,
    /// Every login the owner states for the account.
    logins: Vec<EntryId>,
    keys: EntryId,
    claims: Claims,
    longest: Millis,
}

/// Who signed in on `page`, by the statements in `stated`.
fn known<'a>(
    stated: impl IntoIterator<Item = (EntryId, &'a Statement)>,
    node: &NodeId,
    page: &EntryId,
    (token, nonce): (&str, &Digest),
    now: WallTime,
    slack: Millis,
) -> Result<Known, NotBegun> {
    let stated: Vec<_> = stated.into_iter().collect();
    let (served, longest) = stated
        .iter()
        .find_map(|(id, statement)| match statement {
            Statement::SignInPage(served) if id == page && served.node == *node => {
                match served.signs_in_for {
                    SignsInFor::Sessions { longest } => Some((served, longest)),
                    SignsInFor::Proofs { .. } => None,
                }
            }
            _ => None,
        })
        .ok_or(NotBegun::NoPage)?;
    let (keys, claims) = genuine(&stated, served, token, nonce, now)?;
    if claims.expires.0.saturating_add(slack.0) < now.0
        || claims.issued.0 > now.0.saturating_add(slack.0)
    {
        return Err(NotBegun::OutOfTime);
    }
    let people = stated.iter().filter_map(|(id, statement)| match statement {
        Statement::Login(Login {
            principal,
            issuer,
            subject,
        }) if *issuer == served.issuer && **subject == *claims.subject => Some((*principal, *id)),
        _ => None,
    });
    let (people, logins): (Vec<PrincipalId>, Vec<EntryId>) = people.unzip();
    let Some(person) = people.first().copied() else {
        return Err(NotBegun::NobodyByIt {
            issuer: Arc::clone(&served.issuer),
            subject: claims.subject,
        });
    };
    // NOTE(ts): when an account passes to somebody else and the owner has
    // not yet withdrawn the old statement, nobody gets in by it.
    if people.iter().any(|other| *other != person) {
        return Err(NotBegun::SeveralByIt);
    }
    Ok(Known {
        person,
        logins,
        keys,
        claims,
        longest,
    })
}

/// Checks the token against each set of keys that is young enough now. A
/// provider that changed its keys has several.
fn genuine(
    stated: &[(EntryId, &Statement)],
    page: &SignInPage,
    token: &str,
    nonce: &Digest,
    now: WallTime,
) -> Result<(EntryId, Claims), NotBegun> {
    let mut refused = NotBegun::NoKeys;
    for (id, statement) in stated {
        if let Statement::IssuerKeys(keys) = statement
            && keys.issuer == page.issuer
            && now <= keys.not_after
        {
            match check(token, keys, &page.client, &nonce.to_string()) {
                Ok(claims) => return Ok((*id, claims)),
                Err(BadToken::UnknownKey) if refused != NotBegun::NoKeys => {}
                Err(bad) => refused = bad.into(),
            }
        }
    }
    Err(refused)
}

/// The statement of a session that a person signed in for on a page of
/// `node`. The node signs it as an entry under the owner.
///
/// `stated` is every statement in force under the owner, and `slack` how far
/// the provider's clock may be from this node's.
///
/// # Errors
///
/// Says why there is no session.
pub fn begin<'a>(
    stated: impl IntoIterator<Item = (EntryId, &'a Statement)>,
    node: &NodeId,
    (terms, token): (SessionTerms, Arc<str>),
    now: WallTime,
    slack: Millis,
) -> Result<Session, NotBegun> {
    let known = known(
        stated,
        node,
        &terms.page,
        (&token, &terms.nonce()),
        now,
        slack,
    )?;
    if !known.logins.contains(&terms.login) {
        return Err(NotBegun::AnotherLogin);
    }
    if let Some(claim) = unexpected_claim(&token)? {
        return Err(NotBegun::UnexpectedClaim { claim });
    }
    let last = known.claims.issued.0.saturating_add(known.longest.0);
    if terms.not_after < now || terms.not_after.0 > last {
        return Err(NotBegun::TooLong);
    }
    Ok(Session {
        terms,
        keys: known.keys,
        token,
    })
}

/// Who may read on one connection, and until when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub person: PrincipalId,
    pub until: WallTime,
}

/// Lets a page that keeps no key read on one connection, as the person who
/// signed in for its challenge. Nothing is stated, so no other node learns
/// of it, and nothing can be written by it.
///
/// # Errors
///
/// Says why the connection may not read.
pub fn read_only<'a>(
    stated: impl IntoIterator<Item = (EntryId, &'a Statement)>,
    welcome: &Welcome,
    page: &EntryId,
    token: &str,
    now: WallTime,
    slack: Millis,
) -> Result<Reading, NotBegun> {
    let nonce = welcome.nonce(page);
    let known = known(stated, &welcome.node, page, (token, &nonce), now, slack)?;
    Ok(Reading {
        person: known.person,
        until: WallTime(known.claims.issued.0.saturating_add(known.longest.0)),
    })
}
