use myko_federation::{NodeId, ScopeId};

/// Durable source selection supplied once at the retained registration edge.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FederatedRequest {
    pub source_node: Option<NodeId>,
    pub scope_id: Option<ScopeId>,
}
