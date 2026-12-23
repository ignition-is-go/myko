//! One permission change is one transaction on the shared log, and a host
//! that tails the log applies its rows together.
//!
//! The fixtures are the rows a writer persists for a revoke and for deleting
//! a role with its binding, read back as a second host applies them.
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

use hyphae::{Materialize, Watchable};
use myko::prelude::ToValue;
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    item::Eventable,
    request::RequestContext,
    server::{
        CheckedPersistError, EventRecord, MykoServerContext, PartitionKey, PartitionSchema,
        PersistError, Persister, RevisionGuard,
    },
    wire::{MEvent, MEventType},
};
use myko_auth::{
    AccessPolicy, AuthSession, AuthenticatedIdentity, EntityAction, EntityScope, PermissionCatalog,
    Principal, PrincipalKind, RoleKey, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, CredentialScopeMode, MemoryPermissionStorage,
    OperatorPrincipal, PermissionAuthority, PermissionAuthorityId, PermissionChange,
    PermissionChangeResult, PermissionEffect, PermissionGrantee, PermissionPrincipal,
    PermissionPrincipalKind, PermissionRole, PermissionRoleBinding, PermissionRule, Permissions,
    bootstrap,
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
pub mod space {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item]
    pub struct PqSpace {}
}
pub mod row {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    use std::sync::Arc;
    #[myko::myko_item]
    pub struct PqRow {
        #[myko_partition_key]
        pub space: Arc<str>,
    }
}
use doc::PqDoc;
use note::PqNote;
use row::PqRow;
use space::PqSpace;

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

fn partition_schema() -> PartitionSchema {
    PartitionSchema::new()
        .lifecycle::<PqSpace>()
        .partition_by::<PqRow>(|row| PartitionKey::new(row.space.clone()))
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
        reason: "tailed-change".into(),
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

/// One writer and three phases of its permission events.
struct Phases {
    writer: Host,
    bootstrap: Vec<MEvent>,
    setup: Vec<MEvent>,
    revoke: Vec<MEvent>,
    delete_role: Vec<MEvent>,
}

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
    // The imported bootstrap is its own change, not part of the setup change.
    let bootstrap = capture.take();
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
    Ok(Phases {
        writer,
        bootstrap,
        setup,
        revoke,
        delete_role,
    })
}

fn describe(event: &MEvent) -> String {
    let id = event.item.get("id").and_then(Value::as_str).unwrap_or("?");
    format!("{:?} {}:{}", event.change_type, event.item_type, id)
}

/// A reader tailing the writer's log that records, each time a permission
/// row changes, whether the policy it holds loads.
struct PolicyWatch {
    invalid: Arc<Mutex<Vec<String>>>,
    _subscriptions: Vec<Box<dyn std::any::Any + Send>>,
}

fn watch_policy(reader: &Host) -> PolicyWatch {
    let invalid = Arc::new(Mutex::new(Vec::new()));
    let mut subscriptions: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
    for entity_type in [
        PermissionRole::ENTITY_NAME_STATIC,
        PermissionRoleBinding::ENTITY_NAME_STATIC,
        PermissionAuthority::ENTITY_NAME_STATIC,
    ] {
        let permissions = reader.permissions.clone();
        let invalid = invalid.clone();
        let guard = reader
            .context
            .registry
            .get_or_create(entity_type)
            .entries()
            .materialize()
            .subscribe(move |_| {
                if let Err(error) = permissions.snapshot() {
                    invalid
                        .lock()
                        .unwrap()
                        .push(format!("{entity_type}: {error}"));
                }
            });
        subscriptions.push(Box::new(guard));
    }
    PolicyWatch {
        invalid,
        _subscriptions: subscriptions,
    }
}

#[test]
fn a_permission_change_is_written_under_one_transaction() -> TestResult {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Phases {
        setup,
        revoke,
        delete_role,
        ..
    } = writer_phases()?;
    for (name, events) in [
        ("setup", &setup),
        ("revoke", &revoke),
        ("delete_role", &delete_role),
    ] {
        let first = events.first().ok_or("no events")?;
        assert!(
            events.iter().all(|event| event.tx == first.tx),
            "{name} rows carry different transactions: {:?}",
            events
                .iter()
                .map(|e| (describe(e), e.tx.to_string()))
                .collect::<Vec<_>>()
        );
    }
    assert!(delete_role.len() >= 3, "binding, role and authority rows");
    let txs: std::collections::HashSet<_> = [&setup, &revoke, &delete_role]
        .iter()
        .filter_map(|events| events.first().map(|event| event.tx.clone()))
        .collect();
    assert_eq!(txs.len(), 3, "each change has its own transaction");
    Ok(())
}

#[test]
fn a_tailing_host_applies_a_role_deletion_without_an_invalid_policy() -> TestResult {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Phases {
        writer,
        setup,
        revoke,
        delete_role,
        ..
    } = writer_phases()?;
    for partitioned in [false, true] {
        let builder = MykoServer::builder();
        let builder = if partitioned {
            builder.with_partitions(partition_schema())
        } else {
            builder
        };
        let reader = host(builder.build())?;
        let from: Vec<MEvent> = setup
            .iter()
            .chain(&revoke)
            .map(|event| from_writer(event, &writer))
            .collect();
        reader.context.apply_logged_events(&from);
        assert!(!holds_editor(&reader, "alice"), "partitioned={partitioned}");

        let watch = watch_policy(&reader);
        let rows: Vec<MEvent> = delete_role
            .iter()
            .map(|event| from_writer(event, &writer))
            .collect();
        reader.context.apply_logged_events(&rows);

        assert!(
            watch.invalid.lock().unwrap().is_empty(),
            "partitioned={partitioned}: policy was invalid while a role's rows applied: {:?}",
            watch.invalid.lock().unwrap()
        );
        let snapshot = reader.permissions.snapshot()?.ok_or("policy missing")?;
        assert!(
            snapshot
                .document
                .roles
                .iter()
                .all(|role| role.id.as_ref() != "viewer")
        );
        assert!(
            snapshot
                .document
                .bindings
                .iter()
                .all(|b| b.role_id.as_ref() != "viewer")
        );
    }
    Ok(())
}

type WhileTheEditWaits = Box<dyn Fn() + Send + Sync>;

/// A log that refuses a checked edit after something else happened.
#[derive(Default)]
struct Refusing(Mutex<Option<WhileTheEditWaits>>);
impl Persister for Refusing {
    fn persist(&self, _: MEvent) -> Result<(), PersistError> {
        Ok(())
    }
    fn tails_own_rows(&self) -> bool {
        true
    }
    fn persist_checked(
        &self,
        _: Vec<EventRecord>,
        _: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        let meanwhile = self.0.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile();
        }
        Err(CheckedPersistError::Conflict { actual: None })
    }
}

/// Another host deletes a role while this host's edit of the role's binding
/// waits for the log, which then refuses the edit.
#[test]
fn a_role_deletion_that_meets_a_refused_edit_never_leaves_the_policy_invalid() -> TestResult {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let phases = writer_phases()?;
    let from_the_log = |events: &[MEvent]| -> Vec<MEvent> {
        events
            .iter()
            .map(|event| from_writer(event, &phases.writer))
            .collect()
    };
    let log = Arc::new(Refusing::default());
    let reader = host(
        MykoServer::builder()
            .with_default_persister(log.clone())
            .build(),
    )?;
    for change in [&phases.bootstrap, &phases.setup, &phases.revoke] {
        reader.context.apply_logged_events(&from_the_log(change));
    }
    let watch = watch_policy(&reader);
    let deletion = from_the_log(&phases.delete_role);
    let context = reader.context.clone();
    *log.0.lock().unwrap() = Some(Box::new(move || {
        std::thread::scope(|scope| {
            scope.spawn(|| context.apply_logged_events(&deletion));
        });
    }));
    let edit = PermissionChange::DeleteRoleBinding(binding_id("viewer", "bob").into());
    assert!(apply(&reader, vec![edit]).is_err());
    assert!(log.0.lock().unwrap().is_none(), "the edit reached the log");

    assert_eq!(*watch.invalid.lock().unwrap(), Vec::<String>::new());
    let policy = reader.permissions.snapshot()?.ok_or("policy missing")?;
    let document = &policy.document;
    assert!(document.roles.iter().all(|r| r.id.as_ref() != "viewer"));
    assert!(
        document
            .bindings
            .iter()
            .all(|b| b.role_id.as_ref() != "viewer")
    );
    Ok(())
}

#[test]
fn one_row_named_twice_in_a_change_keeps_its_last_state() -> TestResult {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reader = host(MykoServer::builder().build())?;
    let source = uuid::Uuid::new_v4().to_string();
    let mut first = note_event("n1", &source);
    let mut second = note_event("n1", &source);
    let mut other = note_event("n2", &source);
    for event in [&mut first, &mut second, &mut other] {
        event.tx = "one-change".into();
    }
    second.item = serde_json::json!({ "id": "n1", "value": 2 });
    reader.context.apply_logged_events(&[first, second, other]);
    let stored = reader
        .context
        .registry
        .get_or_create(PqNote::ENTITY_NAME_STATIC)
        .get_value(&Arc::from("n1"))
        .ok_or("n1 missing")?;
    assert_eq!(stored.to_value().get("value"), Some(&Value::from(2)));
    assert!(has_note(&reader, "n2"));
    Ok(())
}

fn pg_url() -> Option<String> {
    std::env::var("MYKO_PERMISSIONS_TEST_POSTGRES").ok()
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

/// Two rows of one change committed in one Postgres transaction, tailed by a
/// running host.
#[test]
#[ignore = "requires an isolated MYKO_PERMISSIONS_TEST_POSTGRES database"]
fn a_role_deleted_through_the_log_never_leaves_the_policy_invalid() -> TestResult {
    let Some(url) = pg_url() else {
        return Err("MYKO_PERMISSIONS_TEST_POSTGRES is unset".into());
    };
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Phases {
        writer,
        setup,
        revoke,
        delete_role,
        ..
    } = writer_phases()?;
    let config = PostgresConfig {
        url: url.clone(),
        table: "tailed_events".into(),
        channel: "tailed_events".into(),
    };
    let mut admin = postgres::Client::connect(&url, postgres::NoTls)?;
    admin.batch_execute(
        "DROP TABLE IF EXISTS tailed_events CASCADE; DROP TABLE IF EXISTS tailed_events_latest CASCADE; \
         DROP TABLE IF EXISTS tailed_events_transactions CASCADE; DROP TABLE IF EXISTS tailed_events_schema_migrations CASCADE",
    )?;
    let reader = pg_host(&config)?;
    let watch = watch_policy(&reader);
    for phase in [&setup, &revoke] {
        let mut open = admin.transaction()?;
        for event in phase {
            insert(&mut open, "tailed_events", &from_writer(event, &writer))?;
        }
        open.commit()?;
    }
    wait_for("revoke on the tailing host", || {
        !holds_editor(&reader, "alice") && reader.permissions.snapshot().is_ok_and(|p| p.is_some())
    })?;
    let mut open = admin.transaction()?;
    for event in &delete_role {
        insert(&mut open, "tailed_events", &from_writer(event, &writer))?;
    }
    open.commit()?;
    wait_for("role deletion on the tailing host", || {
        reader
            .permissions
            .snapshot()
            .ok()
            .flatten()
            .is_some_and(|policy| {
                policy
                    .document
                    .roles
                    .iter()
                    .all(|r| r.id.as_ref() != "viewer")
            })
    })?;
    assert!(
        watch.invalid.lock().unwrap().is_empty(),
        "policy was invalid while rows applied: {:?}",
        watch.invalid.lock().unwrap()
    );
    Ok(())
}

fn note_count(host: &Host) -> usize {
    host.context
        .registry
        .get_or_create(PqNote::ENTITY_NAME_STATIC)
        .snapshot()
        .len()
}

/// One writer, transactions of three rows, more rows than one fetch page:
/// a page boundary never splits a change.
#[test]
#[ignore = "requires an isolated MYKO_PERMISSIONS_TEST_POSTGRES database"]
fn a_tailing_host_never_holds_part_of_a_logged_change() -> TestResult {
    let Some(url) = pg_url() else {
        return Err("MYKO_PERMISSIONS_TEST_POSTGRES is unset".into());
    };
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let config = PostgresConfig {
        url: url.clone(),
        table: "tailed_stress".into(),
        channel: "tailed_stress".into(),
    };
    let mut admin = postgres::Client::connect(&url, postgres::NoTls)?;
    admin.batch_execute(
        "DROP TABLE IF EXISTS tailed_stress CASCADE; DROP TABLE IF EXISTS tailed_stress_latest CASCADE; \
         DROP TABLE IF EXISTS tailed_stress_transactions CASCADE; DROP TABLE IF EXISTS tailed_stress_schema_migrations CASCADE",
    )?;
    let reader = pg_host(&config)?;
    let partial = Arc::new(Mutex::new(Vec::<usize>::new()));
    let observed = {
        let partial = partial.clone();
        let context = reader.context.clone();
        reader
            .context
            .registry
            .get_or_create(PqNote::ENTITY_NAME_STATIC)
            .entries()
            .materialize()
            .subscribe(move |_| {
                let held = context
                    .registry
                    .get_or_create(PqNote::ENTITY_NAME_STATIC)
                    .snapshot()
                    .len();
                if held % 3 != 0 {
                    partial.lock().unwrap().push(held);
                }
            })
    };
    let source = uuid::Uuid::new_v4().to_string();
    let transactions = 1500;
    for t in 0..transactions {
        let tx = uuid::Uuid::new_v4().to_string();
        let mut open = admin.transaction()?;
        for r in 0..3 {
            let mut event = note_event(&format!("t{t}-r{r}"), &source);
            event.tx = tx.clone().into();
            insert(&mut open, "tailed_stress", &event)?;
        }
        open.commit()?;
    }
    wait_for("every row on the tailing host", || {
        note_count(&reader) == transactions * 3
    })?;
    drop(observed);
    assert!(
        partial.lock().unwrap().is_empty(),
        "the host held part of a change: {:?}",
        partial.lock().unwrap().iter().take(10).collect::<Vec<_>>()
    );
    Ok(())
}
