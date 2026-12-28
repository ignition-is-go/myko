//! Who may read and write under a root, changed while everything runs.
//!
//! Whoever founded a root owns it. These commands let its owner give a node or
//! a principal access to it, whole or for one type, and take that away again.
//! A node that is given access copies what it may read and shows it. With the
//! right to write, what it writes under the root goes back to the owner.
//!
//! # Who may call them
//!
//! Whoever may write the row that is the root. The write gate answers it, as
//! for a write of that row: an administrator may, and so may a person with a
//! grant to write the row. A person who cannot read the row is told that it
//! is not there. A command of the server itself is not asked.

use std::sync::Arc;

use crate::{
    command::{CommandContext, CommandError, CommandHandler},
    core::capability::{EventPublishing, RequestScoped, ServerScoped},
    prelude::*,
    server::{RootAccess, RootAccessKind},
};

#[myko_report_output]
pub struct RootAccessChanged {
    pub root_type: String,
    pub root_id: String,
}

/// Gives a node or a principal access to a root of this server.
#[myko_command(RootAccessChanged)]
pub struct GiveRootAccess {
    /// The type of the row that is the root.
    pub root_type: String,
    pub root_id: String,
    /// The key of a node or the id of a principal, as the health of the
    /// network shows them.
    pub to: String,
    /// Whether it may write too. Whoever may write may read.
    pub write: bool,
    /// The one type it is for. Without it, the whole root.
    pub item_type: Option<String>,
}

/// Takes away what [`GiveRootAccess`] gave with the same `to` and
/// `item_type`. What was copied until then stays with whoever copied it, and
/// nothing more is.
#[myko_command(RootAccessChanged)]
pub struct RemoveRootAccess {
    pub root_type: String,
    pub root_id: String,
    pub to: String,
    pub item_type: Option<String>,
}

fn change(
    ctx: &CommandContext,
    command: &str,
    change: RootAccess,
) -> Result<RootAccessChanged, CommandError> {
    let failure = |why: String| CommandError::new(ctx.tx().to_owned(), command.to_owned(), why);
    let server = ctx.__server_ctx();
    let (ty, id) = (&change.root_type, &change.root_id);
    let stored = server.registry.get(ty);
    let row = stored
        .and_then(|rows| rows.get_value(&Arc::from(&**id)))
        .ok_or_else(|| failure(format!("{ty} not found: {id}")))?;
    server
        .may_write_row(ctx.__write_authority(), &row)
        .map_err(|denied| failure(denied.to_string()))?;
    let network = server
        .network()
        .ok_or_else(|| failure("this server is not joined to a network".to_owned()))?;
    network.change_access(&change).map_err(failure)?;
    Ok(RootAccessChanged {
        root_type: change.root_type,
        root_id: change.root_id,
    })
}

impl CommandHandler for GiveRootAccess {
    fn execute(self, ctx: CommandContext) -> Result<RootAccessChanged, CommandError> {
        let access = if self.write {
            RootAccessKind::Write
        } else {
            RootAccessKind::Read
        };
        change(
            &ctx,
            "GiveRootAccess",
            RootAccess {
                root_type: self.root_type,
                root_id: self.root_id,
                to: self.to,
                access: Some(access),
                item_type: self.item_type,
            },
        )
    }
}

impl CommandHandler for RemoveRootAccess {
    fn execute(self, ctx: CommandContext) -> Result<RootAccessChanged, CommandError> {
        change(
            &ctx,
            "RemoveRootAccess",
            RootAccess {
                root_type: self.root_type,
                root_id: self.root_id,
                to: self.to,
                access: None,
                item_type: self.item_type,
            },
        )
    }
}
