//! Transport-neutral federation primitives for Myko.
//!
//! This crate deliberately has no socket, HTTP, Iroh, Tokio, or storage-engine
//! dependency. A node is an authenticated command/history endpoint. It also
//! provides a bounded [`LiveEventHub`] for coalescible, non-authoritative state.
//! Network protocols and durable storage implement adapters around these
//! transport-neutral contracts.

#![forbid(unsafe_code)]
// Authorization denials carry the same structured report returned on the wire;
// boxing it would make every policy consumer allocate merely to propagate it.
#![allow(clippy::result_large_err)]

mod access_failure;
mod attestation;
mod authority;
mod causal;
mod command_history;
mod control;
mod control_chain;
pub mod control_quorum;
mod entity_store;
pub mod entry;
mod execution_assignment;
mod policy_decision;
mod prepared_effect;
mod publication;
mod reactive;
mod selected;
mod signed_statement;
mod walk;
mod work;

pub use access_failure::{AuthorityUnavailable, AuthorizationFailure};
pub use attestation::RetainedHistoryStatement;
pub use authority::*;
pub use causal::causal_replay;
pub use command_history::{CommandHistoryTarget, CommandHistoryTargetError};
pub use control::FrameworkControlEvent;
pub use control_chain::{
    CertifiedControlChain, CertifiedControlContext, CertifiedControlEvidence, ControlAnchor,
    ControlTransition,
};
pub use entity_store::{
    ActingFor, ChangeKind, EdgeRowKey, EntityStore, EntryHeader, HeldEntry, RowUpdates,
};
// NOTE(ts): `entry::Entry` and `entry::EntityRef` stay behind the module path until the
// scope-era `EntityRef` re-exported below is removed.
pub use entry::{
    ActingSlip, Change, EdgeRef, EntryDraft, EntryId, MadeFor, Payload, Subject, TypeName,
};
pub use execution_assignment::{
    ExecutionAssignment, ExecutionAssignmentController, ExecutionAssignmentObservation,
    ExecutionAssignmentsAtHead,
};
pub use policy_decision::PolicyDecision;
pub use prepared_effect::PreparedCommandEffect;
pub use publication::{LivePublication, LivePublicationStream};
pub use signed_statement::SignedRetainedHistoryStatement;
pub use walk::{
    Follow, Introduction, PermissionRole, PresentedSlip, Says, Walk, WalkAccess, WalkBatch, WalkBatchPart,
    WalkBatchRest, WalkCaller, WalkGate,
};
pub use work::{Candidate, Line, Place};

pub use reactive::{
    AuthorizationBlock, CollectionPlan, CompositeFrontier, LiveCollection, LiveCollectionError,
    LiveCollectionHandle, LiveCollectionRevision, LiveCollectionRevisionStream,
    LiveCollectionState, LiveCollectionWriter, LiveSubscription, LiveSubscriptionHandle,
    LiveSubscriptionState, LiveSubscriptionWriter, MapCollectionPlan, RuntimeCollection,
    SubscriptionInterruption, SubscriptionLiveness, UnionCollectionPlan, WeakLiveSubscription,
    live_collection, live_subscription,
};

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque, hash_map::Entry},
    fmt,
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use hyphae::{Cell, CellImmutable, MapDiff, SubscriptionGuard, Watchable as _};
use parking_lot::ReentrantMutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use uuid::Uuid;

pub use myko_items::edge::{Copies, EdgeDeclaration, EdgePreset, EdgeRow, EndType, MykoEdge};
pub use myko_items::{
    __snapshot_item_query, BelongsTo, ConcreteEndpoint, Directed, EdgeEnds, EndpointSpec,
    EntityRef, GeneratedItemQuery, GraphEdge, ItemMutation, ItemProjection, ItemQuery,
    ItemQueryResult, ItemScope, ItemState, MutationOperation, MykoCommand, MykoCommandContract,
    MykoItem, MykoOperation, MykoService, ServiceTypeId, TypedEdgeEnds, Undirected, bytes,
};

#[allow(clippy::redundant_pub_crate)]
mod access;
use access::digest_bytes;
pub use access::*;

#[allow(clippy::redundant_pub_crate)]
mod command;
pub use command::*;

mod commitment;
pub use commitment::*;

#[allow(clippy::redundant_pub_crate)]
mod history;
pub use history::*;
use history::{
    DURABLE_EVENT_PAGE_LIMIT, DURABLE_EVENT_PAGE_SIZE, DurableReplay, command_from_event,
    command_snapshot_supersedes, materialize_command_snapshot, materialize_pending_local_commands,
};
use selected::SelectedQueryRead;
pub use selected::{
    SelectedHistoryManifest, SelectedHistoryManifestError, SelectedHistorySnapshot,
};

#[allow(clippy::redundant_pub_crate)]
mod item;
pub use item::*;
use item::{
    SelectedQueryWake, materialize_command_state_entries, materialize_item_state_entries,
    next_command_state_request, validate_command_state_entry, validate_command_state_request,
};

#[allow(clippy::redundant_pub_crate)]
mod node;
#[cfg(test)]
use node::DeclaredCommand;
pub use node::*;
use node::{
    apply_item_envelope, decode_declared_body, decode_typed_command_state, project_item_history,
    validate_change_batch,
};

#[allow(clippy::redundant_pub_crate)]
mod memory;
use memory::MemoryState;
pub use memory::*;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
