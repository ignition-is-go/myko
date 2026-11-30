//! Where a command that declares no scope is recorded.
//!
//! Each node keeps one log of the commands it ran. The log is the node's own
//! record: nothing copies it, and what a command wrote travels as entries.

use crate::{myko_item, myko_service};

/// Owner of every command that declares no service.
#[myko_service(NodeCommandLog)]
pub struct NodeCommands;

/// One node's log of the commands it ran, identified by the node.
#[myko_item(service = NodeCommands, scope_root)]
pub struct NodeCommandLog {}
