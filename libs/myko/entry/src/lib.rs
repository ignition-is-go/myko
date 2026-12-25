//! The signed entry format: ids, the one byte form of every signed value,
//! chain links, receipts and majority proofs.
//!
//! This crate reads no clock, no file and no source of randomness. The caller
//! supplies them, so it builds the same for a server and for a browser. See
//! the README for the shapes and the seams.

#![forbid(unsafe_code)]

mod bytes;
mod content;
mod decision;
mod entry;
mod hash;
mod header;
mod id;
mod key;
mod key_removal;
mod level;
mod list_change;
mod mark;
mod reads;
mod rounds;
#[cfg(test)]
mod rules;
mod statement;
#[cfg(test)]
mod statement_rules;
mod strict;
mod subject;

pub use bytes::Malformed;
pub use content::{
    ActsBy, Authority, Change, Content, Edit, FieldEdit, FieldEdits, Finish, FinishedTransactions,
    FoundPrincipal, FoundThing, FreshProof, Group, Height, Millis, Opened, Operation, Origin,
    Receipt, Salt, Sealed, Seen, WallTime,
};
pub use decision::{
    Act, Backing, Decided, Decision, Finished, Leaf, RecordChange, StepDown, Strict, Unknown,
};
pub use entry::{
    Delivery, Durable, Entry, Placed, Transient, Unsigned, Unsound, Unverified, Verified, stored,
};
pub use hash::Digest;
pub use header::{
    ChainHead, ContentHash, Header, Lifetime, Link, Opens, Place, RootKind, RuleSet, Sequence,
    SignedHeader, Starts,
};
pub use id::{
    ChainId, DecisionId, EntryId, KeylessId, MigrationId, NodeId, PrincipalId, Root, ThingId,
};
pub use key::{BadSignature, Keypair, PublicKey, Signature, Signer};
pub use key_removal::{Chains, Cut, KeyRemoval, RemovalRefused};
pub use level::{CONTROL, Control, Majors};
pub use list_change::{
    Acceptance, Beside, ListChange, ListRefused, ReceiptStatement, StatedReceipts,
};
pub use mark::{Mark, Marked, StartId};
pub use reads::{Following, SignedReads};
pub use rounds::{
    Keeps, Kept, KeptVote, Message, Motion, NextList, OtherList, OwnRound, Promise, Proposal,
    RecordId, Said, Term, Wants,
};
pub use statement::{
    Access, ActsFor, Grant, Holder, Lending, LendingAccepted, NodeKey, Removal, Removed, Scope,
    Span, Statement,
};
pub use strict::{
    Admission, Ballot, InvalidList, MajorityRefused, Member, NodeList, Proof, RecordVersion, Roles,
    Round, Signs, Vote, is_majority,
};
pub use subject::{EntityRef, Payload, Subject, TypeName};
