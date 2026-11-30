//! Canonical, transport-independent wire messages for Myko nodes.
//!
//! Local sockets, native peer transports, and WebSocket edges
//! serialize these same request and response shapes. Each adapter remains
//! responsible for framing, authentication, and lifecycle supervision.

#![forbid(unsafe_code)]

mod handler;
mod handler_contract;

pub use handler::{
    ErasedHandlerState, ErasedKeyedValue, ErasedViewDelta, HandlerRequest, HandlerStreamRevision,
};
pub use handler_contract::{
    HandlerContract, HandlerOpenRequest, HandlerResultContract, SchemaDocument, TypeSchemaPair,
};

use std::fmt;

use myko_federation::{
    ApprovalDecision, AuthorityPresentation, AuthorityUnavailable, AuthorizationDecision,
    ChallengeId, CommandId, CommandResponse, CommandStatePage, CommandStateRequest,
    CommandStateUpdate, CommandSubmission, CommandWatchRequest, Introduction, ItemFollowRequest,
    ItemStatePage, ItemStateRequest, ItemStateUpdate, LiveEvent, LogPosition, NodeId,
    PresentedSlip, ProvenanceHop, ReplicationBatch, ReplicationSelection, ScopeCatalogPage,
    ScopeId, ScopedReplicationBatch, SelectedReplicationBatch, Walk, WalkBatchPart,
    control_quorum::{
        ControlBallot, ControlTarget, ControlValue, SignedControlProposal, SignedControlVote,
    },
};
use serde::{Deserialize, Serialize};

/// Version of the canonical Myko node message schema.
///
/// Transport adapters may version their framing independently, but a peer must
/// not decode an envelope whose message schema it does not understand.
pub const WIRE_PROTOCOL_VERSION: u32 = 20;

/// A versioned message envelope for framed transports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEnvelope<T> {
    /// Canonical message schema version.
    pub version: u32,
    /// The transport-independent message body.
    pub body: T,
}

impl<T> WireEnvelope<T> {
    /// Wraps a message in the current canonical schema version.
    #[must_use]
    pub const fn new(body: T) -> Self {
        Self {
            version: WIRE_PROTOCOL_VERSION,
            body,
        }
    }

    /// Returns the body when this envelope uses the supported schema version.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedWireVersion`] when a peer sent a newer or older
    /// canonical message schema.
    pub fn into_current(self) -> Result<T, UnsupportedWireVersion> {
        if self.version == WIRE_PROTOCOL_VERSION {
            Ok(self.body)
        } else {
            Err(UnsupportedWireVersion {
                received: self.version,
            })
        }
    }
}

/// A peer sent a canonical message schema this node does not support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedWireVersion {
    /// The schema version received from the peer.
    pub received: u32,
}

impl fmt::Display for UnsupportedWireVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unsupported Myko wire version {}; expected {}",
            self.received, WIRE_PROTOCOL_VERSION
        )
    }
}

impl std::error::Error for UnsupportedWireVersion {}

/// A canonical node request together with its transport-independent destination.
///
/// `None` addresses the node that accepted the connection. A concrete node id
/// asks that node to dispatch locally when it owns the id or forward the same
/// envelope through its federation router otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRequestEnvelope {
    /// Requested destination, or the node that accepted the connection.
    pub destination: Option<NodeId>,
    /// Optional original-principal presentation. It is untrusted until the
    /// destination binds its final executor to the transport-authenticated peer
    /// and validates every hop/approval against its authority journal.
    #[serde(default)]
    pub authority: Option<AuthorityPresentation>,
    /// Store-verifiable delegations reserved for federation routers. Each
    /// forwarding node consumes one hop before opening the next connection.
    #[serde(default)]
    pub forwarding_provenance: Vec<ProvenanceHop>,
    /// The unchanged canonical request to execute at the destination.
    pub request: NodeRequest,
}

impl NodeRequestEnvelope {
    /// Addresses the node that accepted the connection.
    #[must_use]
    pub const fn connected(request: NodeRequest) -> Self {
        Self {
            destination: None,
            authority: None,
            forwarding_provenance: Vec::new(),
            request,
        }
    }

    /// Addresses one node through whichever node accepted the connection.
    #[must_use]
    pub const fn at(destination: NodeId, request: NodeRequest) -> Self {
        Self {
            destination: Some(destination),
            authority: None,
            forwarding_provenance: Vec::new(),
            request,
        }
    }

    /// Attaches a provenance/approval presentation for store-backed validation.
    #[must_use]
    pub fn with_authority(mut self, authority: AuthorityPresentation) -> Self {
        self.authority = Some(authority);
        self
    }

    /// Reserves one attenuating delegation for the next federation hop.
    #[must_use]
    pub fn with_forwarding_hop(mut self, hop: ProvenanceHop) -> Self {
        self.forwarding_provenance.push(hop);
        self
    }
}

/// Operations a Myko peer may request from another node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeRequest {
    /// Identifies the node serving this connection.
    Identify,
    /// Lists application scopes visible to the caller.
    ListScopes {
        /// Exclusive scope cursor.
        after: Option<ScopeId>,
        /// Maximum scopes to return.
        limit: u32,
    },
    /// Pulls authoritative history from the serving node.
    Pull {
        /// Exclusive log cursor.
        after: Option<LogPosition>,
    },
    /// Pulls authoritative history for one scope.
    PullScope {
        /// Scope to pull.
        scope_id: ScopeId,
        /// Exclusive log cursor.
        after: Option<LogPosition>,
    },
    /// Pulls authoritative history matching one durable selection.
    PullSelected {
        /// Services and scopes to include.
        selection: ReplicationSelection,
        /// Exclusive log cursor for this exact selection.
        after: Option<LogPosition>,
    },
    /// Follows authoritative history from the serving node.
    Follow {
        /// Exclusive log cursor.
        after: Option<LogPosition>,
    },
    /// Follows authoritative history for one scope.
    FollowScope {
        /// Scope to follow.
        scope_id: ScopeId,
        /// Exclusive log cursor.
        after: Option<LogPosition>,
    },
    /// Follows authoritative history matching one durable selection.
    FollowSelected {
        /// Services and scopes to include.
        selection: ReplicationSelection,
        /// Exclusive log cursor for this exact selection.
        after: Option<LogPosition>,
    },
    /// Follows what a walk reaches: every entry the caller lacks about it
    /// now, then each later one as the serving node journals it.
    ///
    /// A walk the caller may not have is answered like a walk whose start
    /// does not exist: an open stream that carries no entries.
    FollowWalk {
        /// The starting entity and the edges to follow from it.
        walk: Walk,
        /// Where the caller's last complete batch for this walk ended.
        after: Option<LogPosition>,
        /// The slip the calling node carries, if it carries one.
        #[serde(default)]
        slip: Option<PresentedSlip>,
        /// What the calling node says about itself, and why it calls.
        #[serde(default)]
        introduction: Option<Introduction>,
    },
    /// Follows best-effort live events for explicit topics.
    FollowLive {
        /// Topics to follow.
        topics: Vec<String>,
    },
    /// Submits a command for durable admission.
    Submit {
        /// Command to admit.
        command: CommandSubmission,
    },
    /// Reads the current command snapshot.
    Command {
        /// Command identifier.
        command_id: CommandId,
    },
    /// Reads a page from the command-state catalog.
    CommandState {
        /// Command-state page request.
        request: CommandStateRequest,
    },
    /// Watches a command-state catalog.
    WatchCommands {
        /// Catalog follow request.
        request: CommandWatchRequest,
    },
    /// Watches one command's state.
    WatchCommand {
        /// Command identifier.
        command_id: CommandId,
    },
    /// Requests cancellation of a command.
    Cancel {
        /// Command identifier.
        command_id: CommandId,
        /// Durable cancellation reason.
        reason: String,
    },
    /// Reads a typed item-state page.
    ItemState {
        /// Item-state page request.
        request: ItemStateRequest,
    },
    /// Follows a typed item-state projection.
    FollowItems {
        /// Item projection follow request.
        request: ItemFollowRequest,
    },
    /// Follows one registered reactive application handler.
    FollowHandler(HandlerOpenRequest),
    /// Describes generated payload schemas without executing the registered handler.
    DescribeHandler { request: HandlerRequest },
    /// Records an approval through the same authenticated session boundary.
    ApproveAuthority {
        challenge_id: ChallengeId,
        approved: bool,
    },
    /// Asks this authenticated controller endpoint to persist a prepare vote.
    ControlPrepare {
        target: ControlTarget,
        ballot: ControlBallot,
    },
    /// Asks this authenticated controller endpoint to persist a proposal.
    ControlPropose {
        target: ControlTarget,
        ballot: ControlBallot,
        promises: Vec<SignedControlVote>,
        value: ControlValue,
    },
    /// Asks this authenticated controller endpoint to persist an accept vote.
    ControlAccept {
        target: ControlTarget,
        proposal: Box<SignedControlProposal>,
    },
}

impl NodeRequest {
    /// Stable operation name suitable for diagnostics and metrics labels.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Identify => "identify",
            Self::ListScopes { .. } => "list_scopes",
            Self::Pull { .. } => "pull",
            Self::PullScope { .. } => "pull_scope",
            Self::PullSelected { .. } => "pull_selected",
            Self::Follow { .. } => "follow",
            Self::FollowScope { .. } => "follow_scope",
            Self::FollowSelected { .. } => "follow_selected",
            Self::FollowWalk { .. } => "follow_walk",
            Self::FollowLive { .. } => "follow_live",
            Self::Submit { .. } => "submit",
            Self::Command { .. } => "command",
            Self::CommandState { .. } => "command_state",
            Self::WatchCommands { .. } => "watch_commands",
            Self::WatchCommand { .. } => "watch_command",
            Self::Cancel { .. } => "cancel",
            Self::ItemState { .. } => "item_state",
            Self::FollowItems { .. } => "follow_items",
            Self::FollowHandler(_) => "follow_handler",
            Self::DescribeHandler { .. } => "describe_handler",
            Self::ApproveAuthority { .. } => "approve_authority",
            Self::ControlPrepare { .. } => "control_prepare",
            Self::ControlPropose { .. } => "control_propose",
            Self::ControlAccept { .. } => "control_accept",
        }
    }
}

/// Frames a Myko node emits in response to a [`NodeRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeFrame {
    /// Serving node identity.
    Hello { source_node: NodeId },
    /// Authoritative history batch.
    Batch { batch: Box<ReplicationBatch> },
    /// Authoritative scope-filtered history batch.
    ScopedBatch { batch: Box<ScopedReplicationBatch> },
    /// Authoritative selection-filtered history batch.
    SelectedBatch {
        batch: Box<SelectedReplicationBatch>,
    },
    /// Entries of a followed walk. A batch may span several of these frames;
    /// only the part that ends it moves the follower's cursor.
    WalkBatch { part: Box<WalkBatchPart> },
    /// The serving node's journal ends before the cursor a walk was followed
    /// from. The stream ends here, and the follower asks again from the start.
    WalkCursorUnavailable { available: Option<LogPosition> },
    /// Scope catalog page.
    ScopeCatalog { page: Box<ScopeCatalogPage> },
    /// Command operation result.
    Command { response: Box<CommandResponse> },
    /// Command-state catalog page.
    CommandState { page: Box<CommandStatePage> },
    /// Command catalog is ready to stream updates.
    CommandWatchReady { request: Box<CommandWatchRequest> },
    /// Atomic command-state catalog release at one consumed serving cursor.
    ///
    /// The enclosed update can contain multiple command transitions released
    /// by the same late causal parent; clients must apply the whole batch
    /// before resuming after its cursor.
    CommandUpdate { update: Box<CommandStateUpdate> },
    /// Item-state page.
    ItemState { page: Box<ItemStatePage> },
    /// Item projection is ready to stream updates.
    ItemFollowReady { request: Box<ItemFollowRequest> },
    /// Item-state stream update.
    ItemUpdate { update: Box<ItemStateUpdate> },
    /// Reactive application handler lifecycle state.
    HandlerState {
        revision: HandlerStreamRevision,
        state: Box<ErasedHandlerState>,
    },
    /// Incremental keyed application-view rows after its initial state.
    HandlerViewDelta {
        revision: HandlerStreamRevision,
        delta: Box<ErasedViewDelta>,
    },
    /// Generated application metadata, not assignment, readiness, or a stream permit.
    HandlerContract { contract: Box<HandlerContract> },
    /// First-class permit/deny/challenge result for an authority operation.
    Authorization {
        decision: Box<AuthorizationDecision>,
    },
    /// Authority could not evaluate the request; retry may succeed later.
    AuthorityUnavailable { reason: AuthorityUnavailable },
    /// Immutable approval accepted by the authority journal.
    Approval { decision: Box<ApprovalDecision> },
    /// Durable controller vote recorded by the authenticated controller endpoint.
    ControlVote { vote: Box<SignedControlVote> },
    /// Durable controller proposal recorded by the authenticated controller endpoint.
    ControlProposal {
        proposal: Box<SignedControlProposal>,
    },
    /// Best-effort live event.
    Live { event: Box<LiveEvent> },
    /// Operation failure, represented as a portable diagnostic.
    Error { message: String },
}

impl NodeFrame {
    /// Stable frame name suitable for diagnostics and metrics labels.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Batch { .. } => "batch",
            Self::ScopedBatch { .. } => "scoped_batch",
            Self::SelectedBatch { .. } => "selected_batch",
            Self::WalkBatch { .. } => "walk_batch",
            Self::WalkCursorUnavailable { .. } => "walk_cursor_unavailable",
            Self::ScopeCatalog { .. } => "scope_catalog",
            Self::Command { .. } => "command",
            Self::CommandState { .. } => "command_state",
            Self::CommandWatchReady { .. } => "command_watch_ready",
            Self::CommandUpdate { .. } => "command_update",
            Self::ItemState { .. } => "item_state",
            Self::ItemFollowReady { .. } => "item_follow_ready",
            Self::ItemUpdate { .. } => "item_update",
            Self::HandlerState { .. } => "handler_state",
            Self::HandlerViewDelta { .. } => "handler_view_delta",
            Self::HandlerContract { .. } => "handler_contract",
            Self::Authorization { .. } => "authorization",
            Self::AuthorityUnavailable { .. } => "authority_unavailable",
            Self::Approval { .. } => "approval",
            Self::ControlVote { .. } => "control_vote",
            Self::ControlProposal { .. } => "control_proposal",
            Self::Live { .. } => "live",
            Self::Error { .. } => "error",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_uses_current_schema_version() {
        let envelope = WireEnvelope::new(NodeRequestEnvelope::connected(NodeRequest::Identify));
        assert_eq!(envelope.version, WIRE_PROTOCOL_VERSION);
    }

    #[test]
    fn walk_frames_use_schema_version_seventeen() {
        assert_eq!(WIRE_PROTOCOL_VERSION, 20);
        let old = WireEnvelope {
            version: 16,
            body: NodeRequestEnvelope::connected(NodeRequest::Identify),
        };
        assert_eq!(
            old.into_current(),
            Err(UnsupportedWireVersion { received: 16 })
        );
    }

    #[test]
    fn control_target_requires_realm_and_rejects_extra_anchor_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = ControlTarget {
            realm: ScopeId::new("control"),
            head: myko_federation::control_quorum::ControlHead([1; 32]),
        };
        let mut encoded = serde_json::to_value(&target)?;
        if serde_json::from_value::<ControlTarget>(encoded.clone())? != target {
            return Err("control target did not round-trip".into());
        }
        encoded
            .as_object_mut()
            .ok_or("target is not an object")?
            .remove("realm");
        if serde_json::from_value::<ControlTarget>(encoded).is_ok() {
            return Err("control target did not require a realm".into());
        }
        let mut encoded = serde_json::to_value(&target)?;
        encoded
            .as_object_mut()
            .ok_or("target is not an object")?
            .insert("controllers".to_owned(), serde_json::json!([]));
        if serde_json::from_value::<ControlTarget>(encoded).is_ok() {
            return Err("control target accepted caller-supplied anchor fields".into());
        }
        Ok(())
    }

    #[test]
    fn envelope_rejects_an_unknown_schema_version() {
        let envelope = WireEnvelope {
            version: WIRE_PROTOCOL_VERSION.saturating_add(1),
            body: NodeRequestEnvelope::connected(NodeRequest::Identify),
        };
        assert_eq!(
            envelope.into_current(),
            Err(UnsupportedWireVersion {
                received: WIRE_PROTOCOL_VERSION.saturating_add(1),
            })
        );
    }

    #[test]
    fn messages_use_one_stable_discriminator() {
        assert!(matches!(
            serde_json::to_value(NodeRequest::Identify),
            Ok(serde_json::Value::Object(request))
                if request.get("type") == Some(&serde_json::Value::String("identify".to_owned()))
        ));
        assert!(matches!(
            serde_json::to_value(NodeFrame::Error {
                message: "failed".to_owned(),
            }),
            Ok(serde_json::Value::Object(frame))
                if frame.get("type") == Some(&serde_json::Value::String("error".to_owned()))
        ));
        assert!(matches!(
            serde_json::to_value(NodeFrame::AuthorityUnavailable {
                reason: AuthorityUnavailable::StateNotCurrent,
            }),
            Ok(serde_json::Value::Object(frame))
                if frame.get("type") == Some(&serde_json::Value::String("authority_unavailable".to_owned()))
        ));
    }

    #[test]
    fn destination_does_not_change_the_request_shape() {
        let node_id = NodeId::new();
        let request = NodeRequest::FollowLive {
            topics: vec!["agent:test".to_owned()],
        };
        let connected = NodeRequestEnvelope::connected(request.clone());
        let routed = NodeRequestEnvelope::at(node_id, request.clone());
        assert_eq!(connected.request, request);
        assert_eq!(routed.request, request);
        assert_eq!(connected.destination, None);
        assert_eq!(routed.destination, Some(node_id));
    }
}
