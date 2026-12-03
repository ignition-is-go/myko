//! Persisted grants, reactive permission entities, and protected administration.
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod admin;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use admin::{AdminEmail, PermissionAuthenticator};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod provider;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use provider::PermissionAuthProviderBuilder;
mod commands;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod engine;
pub mod error;
pub mod inspection;
pub mod model;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod operator;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
mod runtime;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub mod storage;
pub use inspection::*;

pub use commands::{
    ApplyPermissionChanges, ApplyPermissionChangesArgs, RemovePermissionGroup,
    RemovePermissionGroupArgs, RemovePermissionMembership, RemovePermissionMembershipArgs,
    RemovePermissionOverride, RemovePermissionOverrideArgs, RemovePermissionPrincipal,
    RemovePermissionPrincipalArgs, RemovePermissionRole, RemovePermissionRoleArgs,
    RemovePermissionRoleBinding, RemovePermissionRoleBindingArgs, UpsertPermissionGroup,
    UpsertPermissionGroupArgs, UpsertPermissionMembership, UpsertPermissionMembershipArgs,
    UpsertPermissionOverride, UpsertPermissionOverrideArgs, UpsertPermissionPrincipal,
    UpsertPermissionPrincipalArgs, UpsertPermissionRole, UpsertPermissionRoleArgs,
    UpsertPermissionRoleBinding, UpsertPermissionRoleBindingArgs,
};
pub use error::{PermissionError, PermissionResult};

/// The entity types that hold persisted permissions. A host keeps them on a
/// durable persister, or grants are lost at restart.
pub const ENTITY_TYPES: [&str; 7] = [
    <PermissionAuthority as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionPrincipal as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionGroup as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionMembership as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionRole as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionRoleBinding as myko::item::Eventable>::ENTITY_NAME_STATIC,
    <PermissionOverride as myko::item::Eventable>::ENTITY_NAME_STATIC,
];
pub use model::*;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use operator::{OperatorPrincipal, bootstrap, recover, replace_as_operator};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use runtime::{CredentialScopeMode, Permissions};
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub use storage::{FilePermissionStorage, MemoryPermissionStorage, PermissionStorage};
