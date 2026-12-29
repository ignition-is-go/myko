//! Persisted grants, reactive permission entities, and protected administration.
// The shapes of the rows this crate stores.
myko::stored_types!();

#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod admin;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use admin::{AdminEmail, PermissionAuthenticator, SUPERADMIN_EMAIL_ENV};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod provider;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use provider::PermissionAuthProviderBuilder;
// Group and Membership stay supported until stored data migrates to roles.
#[allow(deprecated)]
mod commands;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
#[allow(deprecated)]
mod engine;
pub mod error;
#[allow(deprecated)]
pub mod inspection;
pub mod model;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
#[allow(deprecated)]
mod operator;
mod root_access;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
#[allow(deprecated)]
mod runtime;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
#[allow(deprecated)]
pub mod storage;
pub use inspection::*;

pub use commands::{
    ApplyPermissionChanges, ApplyPermissionChangesArgs, ApplyPermissionGrantChanges,
    ApplyPermissionGrantChangesArgs, RemovePermissionGrant, RemovePermissionGrantArgs,
    RemovePermissionGroup, RemovePermissionGroupArgs, RemovePermissionMembership,
    RemovePermissionMembershipArgs, RemovePermissionOverride, RemovePermissionOverrideArgs,
    RemovePermissionPrincipal, RemovePermissionPrincipalArgs, RemovePermissionRole,
    RemovePermissionRoleArgs, RemovePermissionRoleBinding, RemovePermissionRoleBindingArgs,
    RemovePermissionRoleRule, RemovePermissionRoleRuleArgs, SetPermissionGrant,
    SetPermissionGrantArgs, SetPermissionRoleRule, SetPermissionRoleRuleArgs,
    UpsertPermissionGroup, UpsertPermissionGroupArgs, UpsertPermissionMembership,
    UpsertPermissionMembershipArgs, UpsertPermissionOverride, UpsertPermissionOverrideArgs,
    UpsertPermissionPrincipal, UpsertPermissionPrincipalArgs, UpsertPermissionRole,
    UpsertPermissionRoleArgs, UpsertPermissionRoleBinding, UpsertPermissionRoleBindingArgs,
};
pub use error::{PermissionError, PermissionResult};
pub use root_access::{
    GiveRootAccess, GiveRootAccessArgs, RemoveRootAccess, RemoveRootAccessArgs, RootAccessChanged,
};

/// The entity types that hold persisted permissions. A host keeps them on a
/// durable persister, or grants are lost at restart.
#[allow(deprecated)]
pub const ENTITY_TYPES: [&str; 9] = [
    <PermissionAuthority as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionPrincipal as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionGroup as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionMembership as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionRole as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionRoleBinding as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionOverride as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionGrant as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionRoleRule as myko::item::Eventable>::ENTITY_NAME_STATIC,
];
pub use model::*;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use operator::{OperatorPrincipal, bootstrap, recover, replace_as_operator};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use runtime::{CredentialScopeMode, HostGrantSubject, HostGrantUser, Permissions};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use storage::{FilePermissionStorage, MemoryPermissionStorage, PermissionStorage};
