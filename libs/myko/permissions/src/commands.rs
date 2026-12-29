use crate::model::{
    PermissionChange, PermissionChangeResult, PermissionGrant, PermissionGrantChange,
    PermissionGrantId, PermissionGroup, PermissionGroupId, PermissionMembership,
    PermissionMembershipId, PermissionOverride, PermissionOverrideId, PermissionPrincipal,
    PermissionPrincipalId, PermissionRole, PermissionRoleBinding, PermissionRoleBindingId,
    PermissionRoleId, PermissionRoleRule, PermissionRoleRuleId,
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

/// [`ApplyPermissionChanges`] for row-level grants: one atomic batch.
#[myko::myko_command(PermissionChangeResult)]
#[myko_scope(crate::model::PermissionAuthority, write)]
#[myko_scope(crate::model::PermissionAuthority, delete)]
pub struct ApplyPermissionGrantChanges {
    pub expected_revision: u64,
    pub changes: Vec<PermissionGrantChange>,
    pub reason: String,
}
impl CommandHandler for ApplyPermissionGrantChanges {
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
inventory::submit! { PermissionAdminOperation { operation: stringify!(ApplyPermissionGrantChanges) } }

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
permission_command!(SetPermissionGrant, PermissionGrant, write, grant: PermissionGrant, PermissionGrantChange::Upsert);
permission_command!(SetPermissionRoleRule, PermissionRoleRule, write, rule: PermissionRoleRule, crate::model::PermissionRoleRuleChange::Upsert);
permission_command!(RemovePermissionRoleRule, PermissionRoleRule, delete, id: PermissionRoleRuleId, crate::model::PermissionRoleRuleChange::Delete);
permission_command!(RemovePermissionGrant, PermissionGrant, delete, id: PermissionGrantId, PermissionGrantChange::Delete);

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
fn command_error(ctx: &CommandContext, error: impl std::fmt::Display) -> CommandError {
    CommandError::new(
        ctx.req.tx.to_string(),
        ctx.command_id.to_string(),
        error.to_string(),
    )
}

/// Giving and taking access to a root is administration of permissions: a
/// grant of a root opens every type below it. The two commands are myko's own
/// and cannot name the types of this crate, so what they need is declared
/// here.
macro_rules! root_access_command {
    ($command:ident, $action:ident) => {
        // Names the type, so that a command that is renamed does not leave
        // its scope behind.
        #[cfg(not(target_arch = "wasm32"))]
        const _: Option<myko::entities::access::$command> = None;
        #[cfg(not(target_arch = "wasm32"))]
        myko::submit! {
            myko::auth::OperationScopeRegistration {
                kind: myko::auth::OperationKind::Command,
                operation: stringify!($command),
                scopes: &[myko::auth::EntityScope {
                    entity_type: <PermissionGrant as myko::item::Eventable>::ENTITY_NAME_STATIC,
                    action: myko::auth::EntityAction::$action,
                }],
            }
        }
        #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
        inventory::submit! { PermissionAdminOperation { operation: stringify!($command) } }
    };
}
root_access_command!(GiveRootAccess, Write);
root_access_command!(RemoveRootAccess, Delete);
