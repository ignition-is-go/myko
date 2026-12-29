//! Who may read and write under a root, changed while everything runs.
//!
//! Whoever founded a root owns it. These commands let its owner give a node
//! access to it, whole or for one type, and take that away again. A node that
//! is given access copies what it may read and shows it. With the right to
//! write, what it writes under the root goes back to the owner.
//!
//! A node has one grant for the whole root and one for each type. A later
//! one for the same takes the place of the earlier one, so giving the right
//! to read takes a right to write away.
//!
//! Access for a principal, which is every node of it, is not built yet. The
//! command refuses it and gives nothing.
//!
//! # What a holder is answered for
//!
//! Before the owner takes a right to write away, its server asks the holder
//! to write no more and copies what the holder wrote until then. Nothing that
//! the holder answered for is lost that way. A holder that is connected is
//! waited for until it has answered, however slow it is, and the command
//! that takes the right away is answered only then.
//!
//! A holder that is away is waited for as long as
//! `MYKO_NETWORK_PART_WAIT_MS` says, 2 seconds when it is not set, and 0 for
//! no limit. A holder that hangs is away once its connection is lost, which
//! the idle time of the network decides, `MYKO_NETWORK_IDLE_MS`. What such a
//! holder wrote and the owner does not have does not count from then on: the
//! holder keeps those changes in its journal, shows the rows as they count,
//! and names each such row in its log and in the health of the network, with
//! the reason.
//!
//! When access is given, the holder writes only once it holds the grant
//! itself. Until then its server refuses the write, so no write rests on a
//! grant that the owner took away before.
//!
//! A change that waits for the holder gives way to a later change for the
//! same holder and the same part of the root. The later one counts. The
//! command of the earlier one fails and says so.
//!
//! # Who may call them
//!
//! Whoever may administer permissions. A grant of a root opens every type
//! below it, also types that the caller may not read, so the right to write
//! the row that is the root is not enough. An administrator may, and nobody
//! who is not signed in, whatever the policy of the application says.
//!
//! The commands ask that themselves, for whoever called first. So a command
//! of an application that runs one of them is answered by the right of its
//! caller, like every other change of a permission.
//!
//! A request with no caller is refused, as it is for every other change of a
//! permission. That is a saga, a command that the server itself runs, and
//! every request to a server that has permissions and no sign-in: such a
//! server gives a request from outside no caller either, so nothing tells
//! the two apart. Code of the server that is to change access without a
//! caller does not run these commands. It asks the network of the server
//! itself, with `change_access` on what `network()` of the server's context
//! gives, and answers for who may reach that code.
//!
//! A server whose permissions are not attached refuses both.

use myko::command::CommandHandler;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
use myko::{
    command::{CommandContext, CommandError},
    core::capability::{RequestScoped, ServerScoped},
    server::{RootAccess, RootAccessKind},
};

use crate::model::PermissionGrant;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
use crate::{commands::PermissionAdminOperation, runtime::Permissions};

#[myko::myko_report_output]
pub struct RootAccessChanged {
    pub root_type: String,
    pub root_id: String,
}

/// Gives a node access to a root of this server.
#[myko::myko_command(RootAccessChanged)]
#[myko_scope(PermissionGrant, write)]
pub struct GiveRootAccess {
    /// The type of the row that is the root.
    pub root_type: String,
    pub root_id: String,
    /// The key of a node, as the health of the network shows it. The id of a
    /// principal is refused until access for a principal is built.
    pub to: String,
    /// Whether it may write too. Whoever may write may read.
    pub write: bool,
    /// The one type it is for. Without it, the whole root.
    pub item_type: Option<String>,
}

/// Takes away what [`GiveRootAccess`] gave with the same `to` and
/// `item_type`. What was copied until then stays with whoever copied it, and
/// nothing more is.
#[myko::myko_command(RootAccessChanged)]
#[myko_scope(PermissionGrant, delete)]
pub struct RemoveRootAccess {
    pub root_type: String,
    pub root_id: String,
    pub to: String,
    pub item_type: Option<String>,
}

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
inventory::submit! { PermissionAdminOperation { operation: stringify!(GiveRootAccess) } }
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
inventory::submit! { PermissionAdminOperation { operation: stringify!(RemoveRootAccess) } }

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
fn change(
    ctx: &CommandContext,
    command: &str,
    arguments: Result<myko::serde_json::Value, myko::serde_json::Error>,
    change: RootAccess,
) -> Result<RootAccessChanged, CommandError> {
    let failure = |why: String| CommandError::new(ctx.tx().to_owned(), command.to_owned(), why);
    let server = ctx.__server_ctx();
    let arguments = arguments.map_err(|error| failure(error.to_string()))?;
    Permissions::for_context(server)
        .and_then(|permissions| permissions.authorize_root_access(&ctx.req, command, &arguments))
        .map_err(|error| failure(error.to_string()))?;
    let (ty, id) = (&change.root_type, &change.root_id);
    let stored = server.registry.get(ty);
    stored
        .and_then(|rows| rows.get_value(&std::sync::Arc::from(&**id)))
        .ok_or_else(|| failure(format!("{ty} not found: {id}")))?;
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
    #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
    fn execute(self, ctx: CommandContext) -> Result<RootAccessChanged, CommandError> {
        let arguments = myko::serde_json::to_value(&self);
        let access = if self.write {
            RootAccessKind::Write
        } else {
            RootAccessKind::Read
        };
        change(
            &ctx,
            "GiveRootAccess",
            arguments,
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
    #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
    fn execute(self, ctx: CommandContext) -> Result<RootAccessChanged, CommandError> {
        let arguments = myko::serde_json::to_value(&self);
        change(
            &ctx,
            "RemoveRootAccess",
            arguments,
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
