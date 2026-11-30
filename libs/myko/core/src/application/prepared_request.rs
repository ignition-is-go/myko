use myko_federation::{
    AccessTarget, AuthorityPresentation, ChallengeId, CommandId, CommandStateRequest,
    CommandSubmission, CommandWatchRequest, HandlerAccess, Introduction, ItemFollowRequest,
    ItemStateRequest, LogPosition, NodeId, PresentedSlip, ProvenanceHop, ReplicationSelection,
    ScopeId, Walk,
    control_quorum::{
        ControlBallot, ControlTarget, ControlValue, SignedControlProposal, SignedControlVote,
    },
};
use myko_wire::{HandlerRequest, NodeRequest, NodeRequestEnvelope};

/// Exact durable-history selection for one prepared request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistorySelection {
    All,
    Scope(ScopeId),
    Selected(ReplicationSelection),
}

/// One decoded request after its sole interpretation boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedRequest {
    Identify,
    ListScopes {
        after: Option<ScopeId>,
        limit: u32,
    },
    ReadHistory {
        selection: HistorySelection,
        after: Option<LogPosition>,
    },
    FollowHistory {
        selection: HistorySelection,
        after: Option<LogPosition>,
    },
    FollowWalk {
        walk: Walk,
        after: Option<LogPosition>,
        slip: Option<PresentedSlip>,
        introduction: Option<Introduction>,
    },
    FollowLive {
        topics: Vec<String>,
    },
    SubmitCommand(CommandSubmission),
    ReadCommand(CommandId),
    ReadCommands(CommandStateRequest),
    WatchCommands(CommandWatchRequest),
    WatchCommand(CommandId),
    CancelCommand {
        command_id: CommandId,
        reason: String,
    },
    ReadItems(ItemStateRequest),
    FollowItems(ItemFollowRequest),
    FollowHandler {
        request: HandlerRequest,
        observed_contract: Option<Box<myko_wire::HandlerContract>>,
    },
    DescribeHandler(HandlerRequest),
    ApproveAuthority {
        challenge_id: ChallengeId,
        approved: bool,
    },
    ControlPrepare {
        target: ControlTarget,
        ballot: ControlBallot,
    },
    ControlPropose {
        target: ControlTarget,
        ballot: ControlBallot,
        promises: Vec<SignedControlVote>,
        value: ControlValue,
    },
    ControlAccept {
        target: ControlTarget,
        proposal: Box<SignedControlProposal>,
    },
}

impl PreparedRequest {
    /// Return the exact authorization target derived at preparation time.
    #[must_use]
    pub fn access_target(&self) -> AccessTarget {
        match self {
            // NOTE(ts): a walk names no policy target. The serving node's entity
            // grants decide it, and a refusal has to look like an empty walk.
            Self::Identify
            | Self::FollowWalk { .. }
            | Self::ControlPrepare { .. }
            | Self::ControlPropose { .. }
            | Self::ControlAccept { .. } => AccessTarget::NodeIdentity,
            Self::ListScopes { .. } => AccessTarget::ScopeCatalog,
            Self::ReadHistory { selection, .. } | Self::FollowHistory { selection, .. } => {
                AccessTarget::History(match selection {
                    HistorySelection::All => ReplicationSelection::All,
                    HistorySelection::Scope(scope_id) => {
                        ReplicationSelection::Scopes(vec![myko_federation::ScopeSelection::Exact(
                            scope_id.clone(),
                        )])
                    }
                    HistorySelection::Selected(selection) => selection.clone(),
                })
            }
            Self::FollowLive { topics } => AccessTarget::LiveTopics(topics.clone()),
            Self::SubmitCommand(command) => AccessTarget::Command(command.id),
            Self::ReadCommand(command_id)
            | Self::WatchCommand(command_id)
            | Self::CancelCommand { command_id, .. } => AccessTarget::Command(*command_id),
            Self::ReadCommands(request) => AccessTarget::CommandCatalog {
                source_node: request.source_node,
                service_id: request.service_id.clone(),
                scope_id: request.scope_id.clone(),
                command_type: request.command_type.clone(),
            },
            Self::WatchCommands(request) => AccessTarget::CommandCatalog {
                source_node: Some(request.source_node),
                service_id: request.service_id.clone(),
                scope_id: request.scope_id.clone(),
                command_type: request.command_type.clone(),
            },
            Self::ReadItems(request) => AccessTarget::Items {
                source_node: request.source_node,
                service_id: request.service_id.clone(),
                scope_id: request.scope_id.clone(),
                item_type: request.item_type.clone(),
            },
            Self::FollowItems(request) => AccessTarget::Items {
                source_node: Some(request.source_node),
                service_id: request.service_id.clone(),
                scope_id: request.scope_id.clone(),
                item_type: request.item_type.clone(),
            },
            Self::FollowHandler { request, .. } | Self::DescribeHandler(request) => {
                AccessTarget::Handler {
                    access: HandlerAccess {
                        kind: request.kind,
                        service_id: request.service_id.clone(),
                        handler_id: request.handler_id.clone(),
                    },
                    source_node: request.source_node,
                    scope_id: request.scope_id.clone(),
                }
            }
            Self::ApproveAuthority { challenge_id, .. } => {
                AccessTarget::AuthorityApproval(challenge_id.clone())
            }
        }
    }
}

/// Prepared routing and authority provenance for one decoded envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedEnvelope {
    pub destination: Option<NodeId>,
    pub authority: Option<AuthorityPresentation>,
    pub forwarding_provenance: Vec<ProvenanceHop>,
    pub request: PreparedRequest,
    pub access_target: AccessTarget,
}

impl PreparedEnvelope {
    /// Interpret every wire request exactly once.
    #[must_use]
    pub fn from_wire(envelope: NodeRequestEnvelope) -> Self {
        let request = match envelope.request {
            NodeRequest::Identify => PreparedRequest::Identify,
            NodeRequest::ListScopes { after, limit } => {
                PreparedRequest::ListScopes { after, limit }
            }
            NodeRequest::Pull { after } => PreparedRequest::ReadHistory {
                selection: HistorySelection::All,
                after,
            },
            NodeRequest::PullScope { scope_id, after } => PreparedRequest::ReadHistory {
                selection: HistorySelection::Scope(scope_id),
                after,
            },
            NodeRequest::PullSelected { selection, after } => PreparedRequest::ReadHistory {
                selection: HistorySelection::Selected(selection),
                after,
            },
            NodeRequest::Follow { after } => PreparedRequest::FollowHistory {
                selection: HistorySelection::All,
                after,
            },
            NodeRequest::FollowScope { scope_id, after } => PreparedRequest::FollowHistory {
                selection: HistorySelection::Scope(scope_id),
                after,
            },
            NodeRequest::FollowSelected { selection, after } => PreparedRequest::FollowHistory {
                selection: HistorySelection::Selected(selection),
                after,
            },
            NodeRequest::FollowWalk {
                walk,
                after,
                slip,
                introduction,
            } => PreparedRequest::FollowWalk {
                walk,
                after,
                slip,
                introduction,
            },
            NodeRequest::FollowLive { topics } => PreparedRequest::FollowLive { topics },
            NodeRequest::Submit { command } => PreparedRequest::SubmitCommand(command),
            NodeRequest::Command { command_id } => PreparedRequest::ReadCommand(command_id),
            NodeRequest::CommandState { request } => PreparedRequest::ReadCommands(request),
            NodeRequest::WatchCommands { request } => PreparedRequest::WatchCommands(request),
            NodeRequest::WatchCommand { command_id } => PreparedRequest::WatchCommand(command_id),
            NodeRequest::Cancel { command_id, reason } => {
                PreparedRequest::CancelCommand { command_id, reason }
            }
            NodeRequest::ItemState { request } => PreparedRequest::ReadItems(request),
            NodeRequest::FollowItems { request } => PreparedRequest::FollowItems(request),
            NodeRequest::FollowHandler(myko_wire::HandlerOpenRequest {
                request,
                observed_contract,
            }) => PreparedRequest::FollowHandler {
                request,
                observed_contract,
            },
            NodeRequest::DescribeHandler { request } => PreparedRequest::DescribeHandler(request),
            NodeRequest::ApproveAuthority {
                challenge_id,
                approved,
            } => PreparedRequest::ApproveAuthority {
                challenge_id,
                approved,
            },
            NodeRequest::ControlPrepare { target, ballot } => {
                PreparedRequest::ControlPrepare { target, ballot }
            }
            NodeRequest::ControlPropose {
                target,
                ballot,
                promises,
                value,
            } => PreparedRequest::ControlPropose {
                target,
                ballot,
                promises,
                value,
            },
            NodeRequest::ControlAccept { target, proposal } => {
                PreparedRequest::ControlAccept { target, proposal }
            }
        };
        let access_target = request.access_target();
        Self {
            destination: envelope.destination,
            authority: envelope.authority,
            forwarding_provenance: envelope.forwarding_provenance,
            request,
            access_target,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_derives_handler_access_once() {
        let handler = HandlerRequest {
            kind: myko_federation::HandlerKind::View,
            service_id: Some(myko_federation::ServiceId::new("projects")),
            handler_id: "Projects".to_owned(),
            source_node: Some(NodeId::new()),
            scope_id: None,
            params: serde_json::json!({}),
        };
        let prepared = PreparedEnvelope::from_wire(NodeRequestEnvelope::connected(
            NodeRequest::FollowHandler(myko_wire::HandlerOpenRequest {
                request: handler.clone(),
                observed_contract: None,
            }),
        ));
        assert_eq!(
            prepared.access_target,
            AccessTarget::Handler {
                access: HandlerAccess {
                    kind: handler.kind,
                    service_id: handler.service_id,
                    handler_id: handler.handler_id,
                },
                source_node: handler.source_node,
                scope_id: handler.scope_id,
            }
        );
    }

    #[test]
    fn descriptor_preparation_retains_request_kind_and_handler_access() {
        let handler = HandlerRequest {
            kind: myko_federation::HandlerKind::Report,
            service_id: Some(myko_federation::ServiceId::new("records")),
            handler_id: "Count".to_owned(),
            source_node: Some(NodeId::new()),
            scope_id: Some(ScopeId::new("records:one")),
            params: serde_json::json!({}),
        };
        let schema = myko_wire::TypeSchemaPair {
            serialization: myko_wire::SchemaDocument::Boolean(true),
            deserialization: myko_wire::SchemaDocument::Boolean(true),
        };
        let observed = Box::new(myko_wire::HandlerContract {
            serving_node: NodeId::new(),
            service_id: handler.service_id.clone(),
            kind: handler.kind,
            handler_id: handler.handler_id.clone(),
            arguments: schema.clone(),
            result: myko_wire::HandlerResultContract::Value(schema),
        });
        let follow = PreparedEnvelope::from_wire(NodeRequestEnvelope::connected(
            NodeRequest::FollowHandler(myko_wire::HandlerOpenRequest {
                request: handler.clone(),
                observed_contract: Some(observed.clone()),
            }),
        ));
        let describe = PreparedEnvelope::from_wire(NodeRequestEnvelope::connected(
            NodeRequest::DescribeHandler {
                request: handler.clone(),
            },
        ));
        assert_eq!(describe.access_target, follow.access_target);
        assert_eq!(
            follow.request,
            PreparedRequest::FollowHandler {
                request: handler.clone(),
                observed_contract: Some(observed),
            }
        );
        assert_eq!(describe.request, PreparedRequest::DescribeHandler(handler));
    }
}
