//! Two hosts that share one event log. Each host commits against its own view;
//! the other host's rows arrive only when the log delivers them. Holding
//! delivery until both hosts have committed reproduces the race deterministically.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    item::{AnyItem, Eventable},
    request::RequestContext,
    server::MykoServerContext,
};
use myko_auth::{
    AccessPolicy, AuthError, AuthSession, AuthenticatedIdentity, Authenticator, Content,
    Credentials, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef,
    ScopedAuthorizer,
};
use myko_permissions::*;
use myko_server::MykoServer;
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item(securable)]
    pub struct SlProject {
        pub name: String,
    }
}
use project::SlProject;

const ROOT_EMAIL: &str = "root@example.test";
const ISSUER: &str = "fixture";
const ENTITY_TYPES: [&str; 9] = [
    "PermissionAuthority",
    "PermissionPrincipal",
    "PermissionGroup",
    "PermissionMembership",
    "PermissionRole",
    "PermissionRoleBinding",
    "PermissionOverride",
    "PermissionGrant",
    "PermissionRoleRule",
];

fn identity(subject: &str) -> AuthenticatedIdentity {
    AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: ISSUER.into(),
            subject: subject.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: json!({ "email": format!("{subject}@example.test"), "email_verified": true }),
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(10))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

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

struct Host {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Permissions,
    authorizer: Arc<ScopedAuthorizer>,
}

fn host() -> TestResult<Host> {
    attach(Arc::new(MykoServer::builder().build()))
}

fn attach(server: Arc<MykoServer>) -> TestResult<Host> {
    let context = Arc::new(server.ctx());
    let permissions = Permissions::from_entities(CredentialScopeMode::LocalGrants);
    permissions.attach(context.clone())?;
    permissions.set_superadmin_email(Some(AdminEmail::new(ROOT_EMAIL)?));
    let authorizer = Arc::new(ScopedAuthorizer::new(Arc::new(permissions.clone())));
    Ok(Host {
        _server: server,
        context,
        permissions,
        authorizer,
    })
}

/// Every permission row this host holds, as the log would carry them.
fn rows(host: &Host) -> Vec<Arc<dyn AnyItem>> {
    ENTITY_TYPES
        .iter()
        .flat_map(|ty| host.context.registry.get_or_create(ty).items_snapshot())
        .collect()
}

/// Apply rows another host appended to the shared log.
fn deliver(to: &Host, rows: Vec<Arc<dyn AnyItem>>) -> TestResult {
    to.context.replace_batch_any(rows, Vec::new())?;
    quiesce(to);
    Ok(())
}

/// Query views catch up with the registry asynchronously when tests run in
/// parallel; wait until this host's policy view stops changing.
fn quiesce(host: &Host) {
    host.context.settle();
    let view = || format!("{:?}", host.permissions.snapshot());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut last = view();
    let mut stable_since = std::time::Instant::now();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        let next = view();
        if next == last {
            if stable_since.elapsed() >= Duration::from_millis(50) {
                return;
            }
        } else {
            last = next;
            stable_since = std::time::Instant::now();
        }
    }
}

/// Log order: A's commit, then B's. Both hosts end up with the same rows.
fn converge(a: &Host, b: &Host) -> TestResult {
    let (from_a, from_b) = (rows(a), rows(b));
    deliver(b, from_a)?;
    deliver(b, from_b.clone())?;
    deliver(a, from_b)?;
    Ok(())
}

fn revision(host: &Host) -> u64 {
    host.permissions
        .snapshot()
        .ok()
        .flatten()
        .map_or(0, |snapshot| snapshot.revision)
}

fn principal_ids(host: &Host, subject: &str) -> TestResult<Vec<String>> {
    let snapshot = host.permissions.snapshot()?.ok_or("no policy")?;
    Ok(snapshot
        .document
        .principals
        .iter()
        .filter(|principal| principal.subject == subject)
        .map(|principal| principal.id.to_string())
        .collect())
}

fn run(
    host: &Host,
    command: &str,
    execute: impl FnOnce(CommandContext, u64) -> Result<PermissionChangeResult, CommandError>,
) -> TestResult {
    let session = AuthSession::new(identity("root"), host.authorizer.clone());
    let request = RequestContext::from_client("tx".into(), "client".into(), host.context.host_id)
        .with_auth(Some(session));
    let context = CommandContext::new(command.into(), Arc::new(request), host.context.clone());
    execute(context, revision(host)).map_err(|error| std::io::Error::other(error.message))?;
    quiesce(host);
    Ok(())
}

fn changes(host: &Host, changes: Vec<PermissionChange>) -> TestResult {
    run(host, "ApplyPermissionChanges", |context, revision| {
        ApplyPermissionChanges {
            expected_revision: revision,
            changes,
            reason: "shared log".into(),
        }
        .execute(context)
    })
}

fn grant_read(host: &Host, id: &str, project: &str, principal: &str) -> TestResult {
    run(host, "ApplyPermissionGrantChanges", |context, revision| {
        ApplyPermissionGrantChanges {
            expected_revision: revision,
            changes: vec![PermissionGrantChange::Upsert(PermissionGrant {
                id: id.into(),
                authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                resource: PermissionResource {
                    entity_type: SlProject::ENTITY_NAME_STATIC.into(),
                    id: project.into(),
                },
                subject: PermissionGrantSubject::Principal(principal.into()),
                allow: vec![read().to_string()],
            })],
            reason: "shared log".into(),
        }
        .execute(context)
    })
}

fn role(id: &str) -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: id.into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        name: id.into(),
        enabled: true,
        rules: vec![],
    })
}

const fn read() -> EntityScope {
    EntityScope {
        entity_type: SlProject::ENTITY_NAME_STATIC,
        action: EntityAction::Read,
    }
}

fn under(project: &str) -> Content {
    Content::Under(Arc::from([Arc::from([ResourceRef {
        entity_type: SlProject::ENTITY_NAME_STATIC,
        id: project.into(),
    }])]))
}

fn reads(host: &Host, subject: &str, project: &str) -> bool {
    host.permissions
        .access(&identity(subject))
        .allows(read(), &under(project))
}

async fn sign_in(host: &Host, subject: &str) -> TestResult {
    PermissionAuthenticator::new(Arc::new(Tokens), host.permissions.clone())
        .with_user_discovery()
        .authenticate(Credentials {
            bearer: Some(subject.into()),
        })
        .await?;
    quiesce(host);
    Ok(())
}

/// Two hosts with an initialized authority both already hold.
fn initialized_pair() -> TestResult<(Host, Host)> {
    let (a, b) = (host()?, host()?);
    changes(&a, vec![role("members")])?;
    deliver(&b, rows(&a))?;
    assert_eq!(revision(&b), 1);
    Ok((a, b))
}

/// After convergence: one principal per identity, granted access reaches
/// both hosts, and administrators can still edit from either host.
fn assert_usable(a: &Host, b: &Host, subject: &str) -> TestResult {
    let (on_a, on_b) = (principal_ids(a, subject)?, principal_ids(b, subject)?);
    assert_eq!(on_a.len(), 1, "one principal on A: {on_a:?}");
    assert_eq!(on_a, on_b, "both hosts agree on the principal");
    grant_read(a, "grant-usable", "usable", &on_a[0])?;
    deliver(b, rows(a))?;
    assert!(reads(b, subject, "usable") && reads(a, subject, "usable"));
    changes(b, vec![role("after-b")])?;
    deliver(a, rows(b))?;
    assert!(revision(a) == revision(b));
    Ok(())
}

#[tokio::test]
async fn simultaneous_first_sign_in_on_two_hosts_yields_one_principal() -> TestResult {
    let (a, b) = initialized_pair()?;
    // Both hosts admit the same new identity before either sees the other's row.
    sign_in(&a, "u").await?;
    sign_in(&b, "u").await?;
    assert_eq!(principal_ids(&a, "u")?.len(), 1);
    assert_eq!(principal_ids(&b, "u")?.len(), 1);
    converge(&a, &b)?;
    assert!(
        a.permissions.snapshot().is_ok(),
        "{:?}",
        a.permissions.snapshot().err()
    );
    assert!(
        b.permissions.snapshot().is_ok(),
        "{:?}",
        b.permissions.snapshot().err()
    );
    assert_usable(&a, &b, "u")
}

fn operator(subject: &str) -> OperatorPrincipal {
    OperatorPrincipal {
        issuer: ISSUER.into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        name: subject.into(),
    }
}

/// Each host's operator bootstraps the same administrator into its own
/// journal, and each host imports it into the empty shared authority.
#[tokio::test]
async fn simultaneous_bootstrap_on_two_hosts_yields_one_administrator() -> TestResult {
    let (a, b) = (host()?, host()?);
    for target in [&a, &b] {
        let journal = MemoryPermissionStorage::new();
        bootstrap(&journal, operator("owner"), "operator", "first owner")?;
        assert!(target.permissions.import_from(&journal)?);
        quiesce(target);
    }
    converge(&a, &b)?;
    assert!(
        a.permissions.snapshot().is_ok(),
        "{:?}",
        a.permissions.snapshot().err()
    );
    assert!(
        b.permissions.snapshot().is_ok(),
        "{:?}",
        b.permissions.snapshot().err()
    );
    assert_usable(&a, &b, "owner")
}

/// Two operators recover the same new administrator from the same revision.
#[test]
fn simultaneous_recovery_chooses_the_same_principal() -> TestResult {
    let base = MemoryPermissionStorage::new();
    bootstrap(&base, operator("owner"), "operator", "first owner")?;
    let snapshot = base.load()?.ok_or("no policy")?;
    let mut recovered = Vec::new();
    for _ in 0..2 {
        let journal = MemoryPermissionStorage::new();
        journal.compare_and_swap(None, &snapshot)?;
        recover(&journal, operator("rescuer"), "operator", "lost access")?;
        let document = journal.load()?.ok_or("no policy")?.document;
        recovered.push((document.principals, document.bindings));
    }
    assert_eq!(recovered[0], recovered[1]);
    Ok(())
}

#[test]
fn bootstrap_and_recovery_keep_an_existing_principal_id() -> TestResult {
    let journal = MemoryPermissionStorage::new();
    bootstrap(&journal, operator("owner"), "operator", "first owner")?;
    let mut current = journal.load()?.ok_or("no policy")?;
    let owner = current.document.principals[0].id.clone();
    // A principal stored before IDs were derived keeps its random ID.
    current.document.principals.push(PermissionPrincipal {
        id: "legacy-rescuer".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        issuer: ISSUER.into(),
        subject: "rescuer".into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: "rescuer".into(),
        email: None,
    });
    replace_as_operator(
        &journal,
        current.revision,
        current.document,
        "operator",
        "seed",
        false,
    )?;
    recover(&journal, operator("rescuer"), "operator", "lost access")?;
    recover(&journal, operator("owner"), "operator", "again")?;
    let document = journal.load()?.ok_or("no policy")?.document;
    let ids: Vec<_> = document
        .principals
        .iter()
        .map(|p| p.id.to_string())
        .collect();
    assert!(ids.contains(&"legacy-rescuer".to_owned()), "{ids:?}");
    assert!(ids.contains(&owner.to_string()), "{ids:?}");
    assert_eq!(ids.len(), 2);
    Ok(())
}

#[tokio::test]
async fn sign_in_keeps_an_existing_principal_id_and_its_grants() -> TestResult {
    let (a, b) = initialized_pair()?;
    changes(
        &a,
        vec![PermissionChange::UpsertPrincipal(PermissionPrincipal {
            id: "legacy-u".into(),
            authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
            issuer: ISSUER.into(),
            subject: "u".into(),
            kind: PermissionPrincipalKind::User,
            enabled: true,
            name: "u".into(),
            email: None,
        })],
    )?;
    grant_read(&a, "legacy-grant", "p", "legacy-u")?;
    deliver(&b, rows(&a))?;
    sign_in(&a, "u").await?;
    sign_in(&b, "u").await?;
    converge(&a, &b)?;
    for host in [&a, &b] {
        assert_eq!(principal_ids(host, "u")?, vec!["legacy-u".to_owned()]);
        assert!(reads(host, "u", "p"));
    }
    Ok(())
}

/// A store that already holds two principals for one identity, as written by
/// hosts that raced before principal IDs were derived.
#[tokio::test]
async fn an_existing_duplicate_principal_pair_is_merged_instead_of_failing_closed() -> TestResult {
    let (a, b) = initialized_pair()?;
    sign_in(&a, "u").await?;
    let first = principal_ids(&a, "u")?.remove(0);
    let mut twin = a
        .permissions
        .snapshot()?
        .ok_or("no policy")?
        .document
        .principals
        .iter()
        .find(|principal| principal.id.as_ref() == first)
        .ok_or("no principal")?
        .clone();
    twin.id = "zz-twin".into();
    grant_read(&a, "grant-first", "p", &first)?;
    let twin_grant = PermissionGrant {
        id: "grant-twin".into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        resource: PermissionResource {
            entity_type: SlProject::ENTITY_NAME_STATIC.into(),
            id: "q".into(),
        },
        subject: PermissionGrantSubject::Principal(twin.id.clone()),
        allow: vec![read().to_string()],
    };
    deliver(&a, vec![Arc::new(twin), Arc::new(twin_grant)])?;
    deliver(&b, rows(&a))?;
    for host in [&a, &b] {
        assert_eq!(principal_ids(host, "u")?.len(), 1);
        assert!(reads(host, "u", "p") && reads(host, "u", "q"));
    }
    // The next edit stores the merged policy, which removes the twin.
    changes(&a, vec![role("repair")])?;
    deliver(&b, rows(&a))?;
    assert_eq!(
        a.context
            .registry
            .get_or_create("PermissionPrincipal")
            .items_snapshot()
            .len(),
        1
    );
    assert_usable(&a, &b, "u")
}

/// Two hosts on one Postgres event log. Both admit the identity before
/// either has replayed the other's rows, held at a barrier.
/// Run with `MYKO_2HOST_URL=postgres://... cargo test --test shared_log -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_2HOST_URL"]
async fn simultaneous_first_sign_in_on_two_postgres_hosts_yields_one_principal() -> TestResult {
    let url = std::env::var("MYKO_2HOST_URL")?;
    let table = format!("sl_{}", uuid::Uuid::new_v4().simple());
    let mut hosts = Vec::new();
    for _ in 0..2 {
        let server = Arc::new(
            MykoServer::builder()
                .with_postgres(myko_server::postgres::PostgresConfig {
                    url: url.clone(),
                    table: table.clone(),
                    channel: table.clone(),
                })
                .build(),
        );
        let init = server.clone();
        tokio::task::spawn_blocking(move || init.init_postgres_and_wait(Duration::from_secs(30)))
            .await??;
        hosts.push(attach(server)?);
    }
    let (a, b) = (&hosts[0], &hosts[1]);
    changes(a, vec![role("members")])?;
    wait_for(|| revision(b) >= 1).await?;
    // Both hosts check for the principal before either commits one.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let (x, y) = tokio::join!(
        async {
            barrier.wait().await;
            sign_in(a, "u").await
        },
        async {
            barrier.wait().await;
            sign_in(b, "u").await
        }
    );
    x?;
    y?;
    wait_for(|| {
        let ids = |host: &Host| principal_ids(host, "u").ok();
        ids(a).is_some_and(|ids| ids.len() == 1) && ids(a) == ids(b)
    })
    .await?;
    let u = principal_ids(a, "u")?.remove(0);
    grant_read(a, "grant-pg", "p", &u)?;
    wait_for(|| reads(b, "u", "p")).await?;
    changes(b, vec![role("after-b")])?;
    wait_for(|| revision(a) == revision(b)).await
}

async fn wait_for(mut done: impl FnMut() -> bool) -> TestResult {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        if std::time::Instant::now() > deadline {
            return Err("timed out waiting for the other host".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}
