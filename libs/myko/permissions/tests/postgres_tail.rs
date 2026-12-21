//! A host tailing a shared Postgres log applies permission changes whose rows
//! commit after a later row was already read (a revoke must not be skipped).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::{MykoServerContext, PersistError, Persister},
    wire::{MEvent, MEventType},
};
use myko_auth::{
    AccessPolicy, AuthSession, AuthenticatedIdentity, EntityAction, EntityScope, PermissionCatalog,
    Principal, PrincipalKind, RoleKey, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, CredentialScopeMode, MemoryPermissionStorage,
    OperatorPrincipal, PermissionAuthorityId, PermissionChange, PermissionChangeResult,
    PermissionEffect, PermissionGrantee, PermissionPrincipal, PermissionPrincipalKind,
    PermissionRole, PermissionRoleBinding, PermissionRule, Permissions, bootstrap,
};
use myko_server::{MykoServer, postgres::PostgresConfig};
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod doc {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item]
    pub struct PqDoc {
        pub name: String,
    }
}
pub mod note {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    /// Unrelated to permissions: another service's ordinary write.
    #[myko::myko_item]
    pub struct PqNote {
        pub value: i64,
    }
}
use doc::PqDoc;
use note::PqNote;

static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct Capture(Mutex<Vec<MEvent>>);
impl Persister for Capture {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}
impl Capture {
    fn take(&self) -> Vec<MEvent> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn identity(subject: &str) -> TestResult<AuthenticatedIdentity> {
    Ok(AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "fixture".into(),
            subject: subject.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: PermissionCatalog::registered()
            .scopes()
            .map(|scope| scope.to_string())
            .collect(),
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(5))
            .ok_or("expiry")?,
    })
}

struct Host {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Arc<Permissions>,
}

fn host(server: MykoServer) -> TestResult<Host> {
    let server = Arc::new(server);
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    permissions.attach(context.clone())?;
    Ok(Host {
        _server: server,
        context,
        permissions,
    })
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}
fn user(subject: &str) -> PermissionChange {
    PermissionChange::UpsertPrincipal(PermissionPrincipal {
        email: None,
        id: subject.into(),
        authority_id: authority(),
        issuer: "fixture".into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: subject.into(),
    })
}
const fn doc_read() -> EntityScope {
    EntityScope {
        entity_type: PqDoc::ENTITY_NAME_STATIC,
        action: EntityAction::Read,
    }
}
fn role(id: &str) -> PermissionChange {
    PermissionChange::UpsertRole(PermissionRole {
        id: id.into(),
        authority_id: authority(),
        name: id.into(),
        enabled: true,
        rules: vec![PermissionRule {
            scope: doc_read().to_string(),
            effect: PermissionEffect::Allow,
        }],
    })
}
fn binding_id(role: &str, principal: &str) -> String {
    format!("{role}/{principal}")
}
fn assign(role: &str, principal: &str) -> PermissionChange {
    PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
        id: binding_id(role, principal).into(),
        authority_id: authority(),
        role_id: role.into(),
        grantee: PermissionGrantee::Principal(principal.into()),
    })
}

fn apply(writer: &Host, changes: Vec<PermissionChange>) -> TestResult {
    let expected_revision = writer
        .permissions
        .snapshot()?
        .ok_or("snapshot missing")?
        .authority
        .revision;
    let admin = Arc::new(ScopedAuthorizer::new(writer.permissions.clone()));
    let session = AuthSession::new(identity("admin")?, admin);
    let request = RequestContext::from_client(
        "fixture-tx".into(),
        "fixture-client".into(),
        writer.context.host_id,
    )
    .with_auth(Some(session));
    let context = CommandContext::new(
        "ApplyPermissionChanges".into(),
        Arc::new(request),
        writer.context.clone(),
    );
    let result: Result<PermissionChangeResult, CommandError> = ApplyPermissionChanges {
        expected_revision,
        changes,
        reason: "puls14".into(),
    }
    .execute(context);
    result.map_err(|error| std::io::Error::other(error.message))?;
    Ok(())
}

fn holds_editor(host: &Host, subject: &str) -> bool {
    host.permissions
        .access(&identity(subject).unwrap())
        .who()
        .roles
        .contains(&RoleKey("editor".into()))
}

fn from_writer(event: &MEvent, writer: &Host) -> MEvent {
    let mut event = event.clone();
    if event.source_id.is_none() {
        event.source_id = Some(writer.context.host_id.to_string().into());
    }
    event
}

type Phases = (Host, Vec<MEvent>, Vec<MEvent>, Vec<MEvent>);

/// One writer and three phases of its permission events.
fn writer_phases() -> TestResult<Phases> {
    let capture = Arc::new(Capture::default());
    let writer = host(
        MykoServer::builder()
            .with_default_persister(capture.clone())
            .build(),
    )?;
    let seed = MemoryPermissionStorage::new();
    bootstrap(
        &seed,
        OperatorPrincipal {
            issuer: "fixture".into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    assert!(writer.permissions.import_from(&seed)?);
    apply(
        &writer,
        vec![
            user("alice"),
            user("bob"),
            role("editor"),
            role("viewer"),
            assign("editor", "alice"),
            assign("viewer", "bob"),
        ],
    )?;
    let setup = capture.take();
    apply(
        &writer,
        vec![PermissionChange::DeleteRoleBinding(
            binding_id("editor", "alice").into(),
        )],
    )?;
    let revoke = capture.take();
    apply(
        &writer,
        vec![
            PermissionChange::DeleteRoleBinding(binding_id("viewer", "bob").into()),
            PermissionChange::DeleteRole("viewer".into()),
        ],
    )?;
    let delete_role = capture.take();
    Ok((writer, setup, revoke, delete_role))
}

fn pg_url() -> Result<String, std::env::VarError> {
    std::env::var("MYKO_PROVENANCE_TEST_POSTGRES")
}

fn insert(
    client: &mut impl postgres::GenericClient,
    table: &str,
    event: &MEvent,
) -> TestResult<i64> {
    let item_id = event
        .item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let change = match event.change_type {
        MEventType::SET => "SET",
        MEventType::DEL => "DEL",
    };
    let source: Option<String> = event.source_id.as_ref().map(ToString::to_string);
    let row = client.query_one(
        &format!(
            "INSERT INTO \"{table}\" (item_type, item_id, change_type, tx, source_id, event) \
             VALUES ($1, $2, $3, $4, $5, ($6::text)::jsonb) RETURNING id"
        ),
        &[
            &event.item_type.to_string(),
            &item_id,
            &change,
            &event.tx.to_string(),
            &source,
            &serde_json::to_string(event)?,
        ],
    )?;
    Ok(row.get(0))
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) -> TestResult {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > Duration::from_secs(15) {
            return Err(format!("timed out waiting for {what}").into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn pg_host(config: &PostgresConfig) -> TestResult<Host> {
    let server = MykoServer::builder().with_postgres(config.clone()).build();
    server.init_postgres_and_wait(Duration::from_secs(30))?;
    host(server)
}

fn has_note(host: &Host, id: &str) -> bool {
    host.context
        .registry
        .get_or_create(PqNote::ENTITY_NAME_STATIC)
        .get_value(&Arc::from(id))
        .is_some()
}

fn note_event(id: &str, source: &str) -> MEvent {
    let mut event = MEvent::from_item(
        &PqNote {
            id: id.into(),
            value: 1,
        },
        MEventType::SET,
        source,
    );
    event.source_id = Some(source.into());
    event
}

/// Intent: a revoke whose rows commit after another writer's later row stays
/// applied on a host that was already tailing, as on one that starts afterwards.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_revoke_committing_behind_a_later_row_reaches_a_tailing_host() -> TestResult {
    let url = pg_url()?;
    let _serial = SERIAL.lock().unwrap();
    let (writer, setup, revoke, _) = writer_phases()?;
    let config = PostgresConfig {
        url: url.clone(),
        table: "permission_tail_events".into(),
        channel: "permission_tail_events".into(),
    };
    let mut admin = postgres::Client::connect(&url, postgres::NoTls)?;
    admin.batch_execute(
        "DROP TABLE IF EXISTS permission_tail_events CASCADE; \
         DROP TABLE IF EXISTS permission_tail_events_latest CASCADE; \
         DROP TABLE IF EXISTS permission_tail_events_transactions CASCADE; \
         DROP TABLE IF EXISTS permission_tail_events_schema_migrations CASCADE",
    )?;

    // Host B starts on an empty log and tails the writer's setup.
    let reader = pg_host(&config)?;
    for event in &setup {
        insert(
            &mut admin,
            "permission_tail_events",
            &from_writer(event, &writer),
        )?;
    }
    wait_for("setup on B", || holds_editor(&reader, "alice"))?;

    // The revoke is in flight; another service's write takes a later id and commits first.
    let mut revoker = postgres::Client::connect(&url, postgres::NoTls)?;
    let mut open = revoker.transaction()?;
    for event in &revoke {
        insert(
            &mut open,
            "permission_tail_events",
            &from_writer(event, &writer),
        )?;
    }
    let other = uuid::Uuid::new_v4().to_string();
    insert(
        &mut admin,
        "permission_tail_events",
        &note_event("n1", &other),
    )?;
    wait_for("note n1 on B", || has_note(&reader, "n1"))?;
    open.commit()?;

    wait_for("the revoke on the tailing host", || {
        !holds_editor(&reader, "alice")
    })?;
    // A host started afterwards reads the snapshot; both agree.
    let fresh = pg_host(&config)?;
    assert!(!holds_editor(&fresh, "alice"));
    Ok(())
}

/// A type another service writes to the shared log, which no server here registers.
const FOREIGN: &str = "AnotherServiceRecord";

/// Intent: grants in a shared log are not per service. A grant another service writes,
/// in changes that also hold that service's own records, holds on a host already tailing
/// the log and on one that starts afterwards; neither keeps the other service's records.
#[test]
#[ignore = "requires an isolated MYKO_PROVENANCE_TEST_POSTGRES database"]
fn a_grant_another_service_writes_holds_on_every_host_that_loads_permissions() -> TestResult {
    let url = pg_url()?;
    let _serial = SERIAL.lock().unwrap();
    let (writer, setup, _, _) = writer_phases()?;
    let table = "permission_shared_service_events";
    let config = PostgresConfig {
        url: url.clone(),
        table: table.into(),
        channel: table.into(),
    };
    let mut admin = postgres::Client::connect(&url, postgres::NoTls)?;
    admin.batch_execute(&format!(
        "DROP TABLE IF EXISTS {table} CASCADE; DROP TABLE IF EXISTS {table}_latest CASCADE; \
         DROP TABLE IF EXISTS {table}_transactions CASCADE; \
         DROP TABLE IF EXISTS {table}_schema_migrations CASCADE"
    ))?;

    let tailing = pg_host(&config)?;
    for (n, event) in setup.iter().enumerate() {
        let event = from_writer(event, &writer);
        insert(&mut admin, table, &event)?;
        let mut own = event.clone();
        own.item_type = FOREIGN.into();
        own.item = serde_json::json!({ "id": format!("reading-{n}"), "value": 42 });
        insert(&mut admin, table, &own)?;
    }
    wait_for("the grant on the tailing host", || {
        holds_editor(&tailing, "alice")
    })?;
    let started_after = pg_host(&config)?;
    assert!(holds_editor(&started_after, "alice"));
    for host in [&tailing, &started_after] {
        assert!(host.context.registry.get(FOREIGN).is_none());
    }
    Ok(())
}
