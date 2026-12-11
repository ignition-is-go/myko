use crate::model::{
    PermissionChange, PermissionChangeResult, PermissionGroup, PermissionGroupId,
    PermissionMembership, PermissionMembershipId, PermissionOverride, PermissionOverrideId,
    PermissionOverwrite, PermissionOverwriteChange, PermissionOverwriteId, PermissionPrincipal,
    PermissionPrincipalId, PermissionRole, PermissionRoleBinding, PermissionRoleBindingId,
    PermissionRoleId, PermissionRoleRule, PermissionRoleRuleChange, PermissionRoleRuleId,
};
use myko::command::CommandHandler;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
use myko::command::{CommandContext, CommandError};

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
use crate::runtime::{PermissionEdit, Permissions};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
use myko::core::capability::ServerScoped;

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub struct PermissionAdminOperation {
    pub operation: &'static str,
}
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
inventory::collect!(PermissionAdminOperation);

#[myko::myko_command(PermissionChangeResult)]
#[myko_scope(crate::model::PermissionAuthority, write)]
#[myko_scope(crate::model::PermissionAuthority, delete)]
pub struct ApplyPermissionChanges {
    pub expected_revision: u64,
    pub changes: Vec<PermissionChange>,
    pub reason: String,
}
impl CommandHandler for ApplyPermissionChanges {
    #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
    fn execute(self, ctx: CommandContext) -> Result<PermissionChangeResult, CommandError> {
        let arguments =
            myko::serde_json::to_value(&self).map_err(|error| command_error(&ctx, error))?;
        let runtime = Permissions::for_context(ctx.__server_ctx())
            .map_err(|error| command_error(&ctx, error))?;
        runtime
            .apply(
                &ctx.req,
                &ctx.command_id,
                &arguments,
                PermissionEdit {
                    expected_revision: self.expected_revision,
                    changes: self.changes.into_iter().map(Into::into).collect(),
                    reason: self.reason,
                },
            )
            .map_err(|error| command_error(&ctx, error))
    }
}
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
inventory::submit! { PermissionAdminOperation { operation: stringify!(ApplyPermissionChanges) } }

/// [`ApplyPermissionChanges`] for row-level overwrites: one atomic batch.
#[myko::myko_command(PermissionChangeResult)]
#[myko_scope(crate::model::PermissionAuthority, write)]
#[myko_scope(crate::model::PermissionAuthority, delete)]
pub struct ApplyPermissionOverwriteChanges {
    pub expected_revision: u64,
    pub changes: Vec<PermissionOverwriteChange>,
    pub reason: String,
}
impl CommandHandler for ApplyPermissionOverwriteChanges {
    #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
    fn execute(self, ctx: CommandContext) -> Result<PermissionChangeResult, CommandError> {
        let arguments =
            myko::serde_json::to_value(&self).map_err(|error| command_error(&ctx, error))?;
        let runtime = Permissions::for_context(ctx.__server_ctx())
            .map_err(|error| command_error(&ctx, error))?;
        runtime
            .apply(
                &ctx.req,
                &ctx.command_id,
                &arguments,
                PermissionEdit {
                    expected_revision: self.expected_revision,
                    changes: self.changes.into_iter().map(Into::into).collect(),
                    reason: self.reason,
                },
            )
            .map_err(|error| command_error(&ctx, error))
    }
}
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
inventory::submit! { PermissionAdminOperation { operation: stringify!(ApplyPermissionOverwriteChanges) } }

macro_rules! permission_command {
    ($name:ident, $entity:ident, $action:ident, $payload:ident: $ty:ty, $change:path) => {
        #[myko::myko_command(PermissionChangeResult)]
        #[myko_scope($entity, $action)]
        pub struct $name {
            pub expected_revision: u64,
            pub $payload: $ty,
            pub reason: String,
        }
        impl CommandHandler for $name {
            #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
            fn execute(self, ctx: CommandContext) -> Result<PermissionChangeResult, CommandError> {
                let arguments = myko::serde_json::to_value(&self)
                    .map_err(|error| command_error(&ctx, error))?;
                let runtime = Permissions::for_context(ctx.__server_ctx())
                    .map_err(|error| command_error(&ctx, error))?;
                runtime
                    .apply(
                        &ctx.req,
                        &ctx.command_id,
                        &arguments,
                        PermissionEdit {
                            expected_revision: self.expected_revision,
                            changes: vec![$change(self.$payload).into()],
                            reason: self.reason,
                        },
                    )
                    .map_err(|error| command_error(&ctx, error))
            }
        }
        #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
        inventory::submit! { PermissionAdminOperation { operation: stringify!($name) } }
    };
}
permission_command!(UpsertPermissionPrincipal, PermissionPrincipal, write, principal: PermissionPrincipal, PermissionChange::UpsertPrincipal);
permission_command!(RemovePermissionPrincipal, PermissionPrincipal, delete, id: PermissionPrincipalId, PermissionChange::DeletePrincipal);
permission_command!(UpsertPermissionGroup, PermissionGroup, write, group: PermissionGroup, PermissionChange::UpsertGroup);
permission_command!(RemovePermissionGroup, PermissionGroup, delete, id: PermissionGroupId, PermissionChange::DeleteGroup);
permission_command!(UpsertPermissionMembership, PermissionMembership, write, membership: PermissionMembership, PermissionChange::UpsertMembership);
permission_command!(RemovePermissionMembership, PermissionMembership, delete, id: PermissionMembershipId, PermissionChange::DeleteMembership);
permission_command!(UpsertPermissionRole, PermissionRole, write, role: PermissionRole, PermissionChange::UpsertRole);
permission_command!(RemovePermissionRole, PermissionRole, delete, id: PermissionRoleId, PermissionChange::DeleteRole);
permission_command!(UpsertPermissionRoleBinding, PermissionRoleBinding, write, binding: PermissionRoleBinding, PermissionChange::UpsertRoleBinding);
permission_command!(RemovePermissionRoleBinding, PermissionRoleBinding, delete, id: PermissionRoleBindingId, PermissionChange::DeleteRoleBinding);
permission_command!(UpsertPermissionOverride, PermissionOverride, write, permission_override: PermissionOverride, PermissionChange::UpsertOverride);
permission_command!(RemovePermissionOverride, PermissionOverride, delete, id: PermissionOverrideId, PermissionChange::DeleteOverride);
permission_command!(SetPermissionOverwrite, PermissionOverwrite, write, overwrite: PermissionOverwrite, PermissionOverwriteChange::Upsert);
permission_command!(SetPermissionRoleRule, PermissionRoleRule, write, rule: PermissionRoleRule, PermissionRoleRuleChange::Upsert);
permission_command!(RemovePermissionRoleRule, PermissionRoleRule, delete, id: PermissionRoleRuleId, PermissionRoleRuleChange::Delete);
permission_command!(RemovePermissionOverwrite, PermissionOverwrite, delete, id: PermissionOverwriteId, PermissionOverwriteChange::Delete);

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
fn command_error(ctx: &CommandContext, error: impl std::fmt::Display) -> CommandError {
    CommandError::new(
        ctx.req.tx.to_string(),
        ctx.command_id.to_string(),
        error.to_string(),
    )
}
