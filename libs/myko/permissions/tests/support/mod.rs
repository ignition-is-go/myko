//! Hosts that share one permission authority through one event log. Each
//! test binary supplies how events travel between hosts and uses the parts it needs.
#![allow(dead_code)]

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::MykoServerContext,
};
use myko_auth::{
    AccessPolicy, AuthError, AuthSession, AuthenticatedIdentity, Authenticator, Content,
    Credentials, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef,
    ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    MemoryPermissionStorage, OperatorPrincipal, PermissionAuthenticator, PermissionAuthorityId,
    PermissionChange, PermissionGrant, PermissionGrantChange, PermissionGrantSubject,
    PermissionGrantee, PermissionPrincipal, PermissionPrincipalId, PermissionPrincipalKind,
    PermissionResource, PermissionRole, Permissions, SUPERADMIN_ROLE_ID, bootstrap,
};
use myko_server::MykoServer;
use serde_json::json;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item(securable)]
    pub struct SharedProject {
        pub name: String,
    }
}
use project::SharedProject;

pub const ISSUER: &str = "https://login.example.com/";
pub const OWNER: &str = "owner";

pub fn subject(name: &str) -> String {
    format!("auth0|{name}")
}

/// The verified identity a sign-in as `name` produces.
pub fn identity(name: &str) -> AuthenticatedIdentity {
    AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: ISSUER.into(),
            subject: subject(name),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: json!({ "email": format!("{name}@example.com"), "email_verified": true }),
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(10))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

/// Signs in whoever the bearer token names.
struct Tokens;
impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AuthenticatedIdentity, AuthError>> + Send + '_>,
    > {
        Box::pin(async move {
            credentials
                .bearer
                .as_deref()
                .map(identity)
                .ok_or(AuthError::Unauthenticated)
        })
    }
}

/// One server with the entity-backed permission runtime attached, as an
/// application host runs it.
pub struct Host {
    pub index: usize,
    pub server: Arc<MykoServer>,
    pub context: Arc<MykoServerContext>,
    pub permissions: Permissions,
    authorizer: Arc<ScopedAuthorizer>,
}

impl Host {
    /// Attach permissions to a server that has loaded the log.
    /// # Errors
    /// Fails when the permission runtime refuses to attach.
    pub fn attach(index: usize, server: Arc<MykoServer>) -> TestResult<Self> {
        let context = Arc::new(server.ctx());
        let permissions = Permissions::from_entities(CredentialScopeMode::LocalGrants);
        permissions.attach(context.clone())?;
        let authorizer = Arc::new(ScopedAuthorizer::new(Arc::new(permissions.clone())));
        Ok(Self {
            index,
            server,
            context,
            permissions,
            authorizer,
        })
    }

    /// Sign in through the authenticator a host configures with user discovery.
    pub async fn sign_in(&self, name: &str) -> TestResult {
        PermissionAuthenticator::new(Arc::new(Tokens), self.permissions.clone())
            .with_user_discovery()
            .authenticate(Credentials {
                bearer: Some(name.into()),
            })
            .await?;
        Ok(())
    }

    /// The identity's principals in this host's accepted policy. A policy that
    /// does not load fails with its error.
    pub fn principals(&self, name: &str) -> TestResult<Vec<PermissionPrincipal>> {
        let subject = subject(name);
        let snapshot = self
            .permissions
            .snapshot()
            .map_err(|error| format!("host {} has no usable policy: {error}", self.index))?
            .ok_or("no policy")?;
        Ok(snapshot
            .document
            .principals
            .iter()
            .filter(|principal| principal.issuer == ISSUER && principal.subject == subject)
            .cloned()
            .collect())
    }

    /// Principal rows this host stores for `name`, as the log delivered them,
    /// before the policy reads them.
    pub fn stored_principals(&self, name: &str) -> usize {
        let subject = subject(name);
        self.context
            .registry
            .get_or_create(PermissionPrincipal::ENTITY_NAME_STATIC)
            .items_snapshot()
            .iter()
            .filter_map(|row| row.as_any().downcast_ref::<PermissionPrincipal>())
            .filter(|principal| principal.issuer == ISSUER && principal.subject == subject)
            .count()
    }

    pub fn revision(&self) -> TestResult<u64> {
        Ok(self
            .permissions
            .snapshot()?
            .map_or(0, |snapshot| snapshot.authority.revision))
    }

    /// Whether `name` may read rows of `project`.
    pub fn reads(&self, name: &str, project: &str) -> bool {
        AccessPolicy::access(&self.permissions, &identity(name)).allows(
            EntityScope {
                entity_type: SharedProject::ENTITY_NAME_STATIC,
                action: EntityAction::Read,
            },
            &Content::Under(Arc::from([Arc::from([ResourceRef {
                entity_type: SharedProject::ENTITY_NAME_STATIC,
                id: project.into(),
            }])])),
        )
    }

    /// Run an administration command as `name`, through the command handler
    /// a client's request reaches.
    pub fn administer(&self, name: &str, changes: Vec<PermissionChange>) -> TestResult {
        let context = self.command_context(name, "ApplyPermissionChanges");
        ApplyPermissionChanges {
            expected_revision: self.revision()?,
            changes,
            reason: "administrator edit".into(),
        }
        .execute(context)
        .map_err(|error| format!("host {}: {}", self.index, error.message))?;
        Ok(())
    }

    /// As `name`, let the principal `to` read `project`.
    pub fn grant_read(&self, name: &str, to: &PermissionPrincipalId, project: &str) -> TestResult {
        let context = self.command_context(name, "ApplyPermissionGrantChanges");
        ApplyPermissionGrantChanges {
            expected_revision: self.revision()?,
            changes: vec![PermissionGrantChange::Upsert(PermissionGrant {
                id: uuid::Uuid::new_v4().to_string().into(),
                authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                resource: PermissionResource {
                    entity_type: SharedProject::ENTITY_NAME_STATIC.into(),
                    id: project.into(),
                },
                subject: PermissionGrantSubject::Principal(to.clone()),
                allow: vec![format!("{}:read", SharedProject::ENTITY_NAME_STATIC)],
            })],
            reason: "share a project".into(),
        }
        .execute(context)
        .map_err(|error| format!("host {}: {}", self.index, error.message))?;
        Ok(())
    }

    fn command_context(&self, name: &str, command: &str) -> CommandContext {
        let session = AuthSession::new(identity(name), self.authorizer.clone());
        let request =
            RequestContext::from_client("tx".into(), "client".into(), self.context.host_id)
                .with_auth(Some(session));
        CommandContext::new(command.into(), Arc::new(request), self.context.clone())
    }

    /// Bootstrap this host's empty authority the way a host does at first
    /// start: its operator bootstraps a journal, which the host imports.
    /// `false` when the log already held a policy, so nothing was imported.
    pub fn bootstrap_owner(&self) -> TestResult<bool> {
        let journal = MemoryPermissionStorage::new();
        bootstrap(
            &journal,
            OperatorPrincipal {
                issuer: ISSUER.into(),
                subject: subject(OWNER),
                kind: PermissionPrincipalKind::User,
                name: "Owner".into(),
            },
            "deployment-admin",
            "first administrator",
        )?;
        Ok(self.permissions.import_from(&journal)?)
    }

    /// The one principal this host binds to superadmin.
    pub fn superadmin(&self) -> TestResult<PermissionPrincipalId> {
        let snapshot = self.permissions.snapshot()?.ok_or("no policy")?;
        let bound = snapshot
            .document
            .bindings
            .iter()
            .filter(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
            .collect::<Vec<_>>();
        match bound.as_slice() {
            [binding] => match &binding.grantee {
                PermissionGrantee::Principal(id) => Ok(id.clone()),
                PermissionGrantee::Group(id) => {
                    Err(format!("superadmin bound to group {id}").into())
                }
            },
            _ => Err(format!("host {} binds superadmin {} times", self.index, bound.len()).into()),
        }
    }
}

pub fn role(id: &str) -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: id.into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        name: id.into(),
        enabled: true,
        rules: vec![],
    })
}

/// Every host's policy loads and holds exactly one principal for `name`,
/// the same one on each host.
pub fn one_principal(hosts: &[&Host], name: &str) -> TestResult<PermissionPrincipalId> {
    let mut agreed: Option<PermissionPrincipalId> = None;
    for host in hosts {
        let principals = host.principals(name)?;
        let [principal] = principals.as_slice() else {
            return Err(format!(
                "host {} holds {} principals for {name}",
                host.index,
                principals.len()
            )
            .into());
        };
        if let Some(agreed) = &agreed {
            assert_eq!(
                &principal.id, agreed,
                "hosts disagree on {name}'s principal"
            );
        }
        agreed = Some(principal.id.clone());
    }
    agreed.ok_or_else(|| "no hosts".into())
}

/// The owner can still edit the policy from every host, and each edit
/// reaches the others once `deliver` has run.
pub fn owner_administers(hosts: &[&Host], deliver: impl Fn() -> TestResult) -> TestResult {
    for host in hosts {
        host.administer(OWNER, vec![role(&format!("edited-on-{}", host.index))])?;
        deliver()?;
    }
    let revisions = hosts
        .iter()
        .map(|host| host.revision())
        .collect::<TestResult<Vec<_>>>()?;
    assert!(
        revisions.windows(2).all(|pair| pair.first() == pair.last()),
        "hosts disagree on the revision: {revisions:?}"
    );
    Ok(())
}
