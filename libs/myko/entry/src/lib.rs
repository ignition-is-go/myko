//! The signed entry format: ids, the one byte form of every signed value,
//! chain links, receipts and majority proofs.
//!
//! This crate reads no clock, no file and no source of randomness. The caller
//! supplies them, so it builds the same for a server and for a browser. See
//! the README for the shapes and the seams.

#![forbid(unsafe_code)]

mod asked;
mod bytes;
mod content;
mod entry;
mod hash;
mod header;
mod id;
mod key;
mod level;
mod mark;
mod reads;
mod rounds;
#[cfg(test)]
mod rules;
mod sign_in;
mod statement;
#[cfg(test)]
mod statement_rules;
mod strict;
mod subject;
mod walk;

pub use asked::{AskCursor, AskDigest, AskHead, AskItem};
pub use bytes::{Listed, Malformed, Reader, Writer};
pub use content::{
    ActsBy, Authority, Began, Change, Commands, Content, Edit, FieldEdit, FieldEdits, Finish,
    FinishedInSession, FinishedParts, FinishedTransactions, FoundPrincipal, FoundThing, Group,
    Height, Millis, Opened, Operation, Origin, Receipt, Salt, Sealed, Seen, Undoes, WallTime,
};
pub use entry::{
    Delivery, Durable, Entry, Placed, Transient, Unsigned, Unsound, Unverified, Verified, stored,
};
pub use hash::Digest;
pub use header::{
    ChainHead, ContentHash, Header, Lifetime, Link, Opens, Place, RootKind, RuleSet, Sequence,
    SignedHeader, Starts,
};
pub use id::{ChainId, EntryId, KeylessId, MigrationId, NodeId, PrincipalId, Root, ThingId};
pub use key::{BadSignature, Keypair, PublicKey, Signature, Signer};
pub use level::{CONTROL, Control, Majors};
pub use mark::{Mark, StartId};
pub use reads::{Following, SignedReads};
pub use rounds::{
    Declined, Finished, LatestVote, Memory, Message, Motion, OwnRound, Promise, Promised, Proposal,
    RecordId, Term,
};
pub use sign_in::{
    IssuerKey, IssuerKeys, Login, ProofAccepted, Right, Session, SessionTerms, SignIn, SignInPage,
    SignsInFor, Through,
};
pub use statement::{
    Access, ActsFor, Grant, Holder, Lending, LendingAccepted, NodeKey, Removal, Removed, Scope,
    Span, Statement,
};
pub use strict::{
    Ballot, Cast, Decision, Incoming, InvalidList, ListChange, ListChangeRefused, ListProposal,
    ListVersion, MajorityRefused, Member, NodeList, Outgoing, RecordVersion, Roles, Round, Signs,
    Vote, is_majority,
};
pub use subject::{EntityRef, Payload, Subject, TypeName};
pub use walk::{
    Ask, Bookmark, Counts, Extent, ListedCounts, LookBack, Next, Part, Placing, Reading, Reply,
    Spots, Stop, Told, decode_labels, encode_labels, newest_digest, note_name,
};
