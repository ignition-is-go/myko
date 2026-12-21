//! What one edit and one check cost as the policy grows.
//!
//! `one_edit_writes_only_what_it_changes` runs in the normal suite. The
//! measurement is ignored there; run it in release:
//!
//! ```sh
//! cargo test --release -p myko-permissions --test scale -- --ignored --nocapture
//! ```
//!
//! `MYKO_PERMISSIONS_SCALE_SIZES` (comma-separated record counts) and
//! `MYKO_PERMISSIONS_SCALE_EDITS` (edits per size) override the defaults.
#![allow(clippy::panic_in_result_fn, clippy::print_stdout)]

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    event::MEvent,
    item::Eventable,
    request::RequestContext,
    server::{
        MykoServerContext,
        persister::{PersistError, Persister},
    },
};
use myko_auth::{
    AccessPolicy, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Content, EntityAction,
    EntityScope, OperationKind, Principal, PrincipalKind, ResourceRef, ScopePolicy,
    ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionGrantChanges, CredentialScopeMode, HostGrantSubject,
    PermissionAuthority, PermissionAuthorityId, PermissionGrant, PermissionGrantChange,
    PermissionGrantSubject, PermissionGrantee, PermissionPrincipal, PermissionPrincipalKind,
    PermissionResource, PermissionRoleBinding, Permissions, SUPERADMIN_ROLE_ID,
    derived_principal_id,
};
use myko_server::MykoServer;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod doc {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    #[myko::myko_item(securable)]
    pub struct ScaleDoc {
        pub name: String,
    }
}
use doc::ScaleDoc;

const ISSUER: &str = "scale";
const OWNER: &str = "owner";

/// What a host wrote to its log: one entry per event, with its JSON size.
#[derive(Default)]
struct Written(Mutex<Vec<(Arc<str>, usize)>>);
impl Persister for Written {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        let bytes = serde_json::to_vec(&event).map_or(0, |encoded| encoded.len());
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((event.item_type, bytes));
        Ok(())
    }
}
impl Written {
    fn take(&self) -> Vec<(Arc<str>, usize)> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn authority() -> PermissionAuthorityId {
    PermissionAuthorityId::from(AUTHORITY_ID)
}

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
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(60))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

fn principal(subject: &str) -> PermissionPrincipal {
    PermissionPrincipal {
        id: derived_principal_id(ISSUER, subject),
        authority_id: authority(),
        issuer: ISSUER.into(),
        subject: subject.into(),
        kind: PermissionPrincipalKind::User,
        enabled: true,
        name: subject.into(),
        email: None,
    }
}

fn resource(id: &str) -> PermissionResource {
    PermissionResource {
        entity_type: ScaleDoc::ENTITY_NAME_STATIC.into(),
        id: id.into(),
    }
}

fn read_scope() -> String {
    format!("{}:read", ScaleDoc::ENTITY_NAME_STATIC)
}

fn member(index: usize) -> String {
    format!("member-{index}")
}

/// The log of a server whose policy holds `records` records beside the owner:
/// one principal and one grant per member, as an application that grants each
/// member its own row writes them.
fn stored_policy(records: usize) -> Vec<MEvent> {
    let set = |item: &dyn erased::Row| item.event();
    let owner = principal(OWNER);
    let mut events = vec![
        set(&owner),
        set(&PermissionRoleBinding {
            id: "owner-superadmin".into(),
            authority_id: authority(),
            role_id: SUPERADMIN_ROLE_ID.into(),
            grantee: PermissionGrantee::Principal(owner.id),
        }),
    ];
    for index in 0..records / 2 {
        let row = principal(&member(index));
        let subject = PermissionGrantSubject::Principal(row.id.clone());
        let on = resource(&format!("doc-{index}"));
        events.push(set(&row));
        events.push(set(&PermissionGrant {
            id: PermissionGrant::id_for(&on, &subject),
            authority_id: authority(),
            resource: on,
            subject,
            allow: vec![read_scope()],
        }));
    }
    events.push(MEvent::set_from_value(
        PermissionAuthority::ENTITY_NAME_STATIC,
        json!({
            "id": AUTHORITY_ID,
            "revision": 1,
            // Authority rows written by 7.12 embed the policy; it is no longer read.
            "document": {
                "principals": [], "groups": [], "memberships": [],
                "roles": [], "bindings": [], "overrides": [],
            },
            "changeId": "seed",
            "actor": { "Operator": { "identity": "scale" } },
            "reason": "seed",
            "mode": "Bootstrap",
        }),
        "scale",
    ));
    events
}

mod erased {
    use myko::{
        event::{MEvent, MEventType},
        item::Eventable,
    };

    pub trait Row {
        fn event(&self) -> MEvent;
    }
    impl<T: Eventable> Row for T {
        fn event(&self) -> MEvent {
            MEvent::from_item(self, MEventType::SET, "scale")
        }
    }
}

struct Host {
    _server: Arc<MykoServer>,
    context: Arc<MykoServerContext>,
    permissions: Arc<Permissions>,
    written: Arc<Written>,
    hydrate: Duration,
    attach: Duration,
}

fn host(records: usize) -> TestResult<Host> {
    let events = stored_policy(records);
    let written = Arc::new(Written::default());
    let server = Arc::new(
        MykoServer::builder()
            .with_default_persister(written.clone())
            .build(),
    );
    let started = Instant::now();
    server.hydrate_snapshot(events)?;
    let hydrate = started.elapsed();
    let context = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    let started = Instant::now();
    permissions.attach(context.clone())?;
    let loaded = permissions.snapshot()?.ok_or("the stored policy loads")?;
    let attach = started.elapsed();
    assert_eq!(loaded.authority.revision, 1);
    written.take();
    Ok(Host {
        _server: server,
        context,
        permissions,
        written,
        hydrate,
        attach,
    })
}

impl Host {
    fn revision(&self) -> TestResult<u64> {
        Ok(self
            .permissions
            .snapshot()?
            .map_or(0, |snapshot| snapshot.authority.revision))
    }

    /// The application's path: the host grants a member one more row.
    fn host_grant(&self, edit: usize) -> TestResult {
        self.permissions.set_grant_as_host(
            &resource(&format!("host-doc-{edit}")),
            &HostGrantSubject::Principal(derived_principal_id(ISSUER, &member(0))),
            &[read_scope()],
            "scale",
        )?;
        Ok(())
    }

    /// An administrator's path: the same edit through the command a client sends.
    fn admin_grant(&self, edit: usize) -> TestResult {
        let authorizer = Arc::new(ScopedAuthorizer::new(self.permissions.clone()));
        let session = AuthSession::new(identity(OWNER), authorizer);
        let request =
            RequestContext::from_client("scale-tx".into(), "scale".into(), self.context.host_id)
                .with_auth(Some(session));
        let on = resource(&format!("admin-doc-{edit}"));
        let subject = PermissionGrantSubject::Principal(derived_principal_id(ISSUER, &member(0)));
        ApplyPermissionGrantChanges {
            expected_revision: self.revision()?,
            changes: vec![PermissionGrantChange::Upsert(PermissionGrant {
                id: PermissionGrant::id_for(&on, &subject),
                authority_id: authority(),
                resource: on,
                subject,
                allow: vec![read_scope()],
            })],
            reason: "scale".into(),
        }
        .execute(CommandContext::new(
            "ApplyPermissionGrantChanges".into(),
            Arc::new(request),
            self.context.clone(),
        ))
        .map_err(|error| error.message)?;
        Ok(())
    }

    /// The first row check a member's session makes after an edit.
    fn check(&self, subject: &str, doc: &str) -> bool {
        AccessPolicy::access(self.permissions.as_ref(), &identity(subject)).allows(
            EntityScope {
                entity_type: ScaleDoc::ENTITY_NAME_STATIC,
                action: EntityAction::Read,
            },
            &Content::Under(Arc::from([Arc::from([ResourceRef {
                entity_type: ScaleDoc::ENTITY_NAME_STATIC,
                id: doc.into(),
            }])])),
        )
    }

    /// The operation-level decision every request of a member passes.
    fn decide(&self, subject: &str) {
        let _ = ScopePolicy::decision(
            self.permissions.as_ref(),
            &identity(subject),
            EntityScope {
                entity_type: ScaleDoc::ENTITY_NAME_STATIC,
                action: EntityAction::Write,
            },
            AuthorizationRequest::Discover {
                kind: OperationKind::Command,
                operation: "SetScaleDoc",
            },
        );
    }
}

fn bytes(events: &[(Arc<str>, usize)], entity: &str) -> usize {
    events
        .iter()
        .filter(|(written, _)| written.as_ref() == entity)
        .map(|(_, size)| size)
        .sum()
}

#[test]
fn one_edit_writes_only_what_it_changes() -> TestResult {
    let mut sizes = Vec::new();
    for records in [20, 2000] {
        let host = host(records)?;
        host.host_grant(0)?;
        let events = host.written.take();
        assert_eq!(
            events.len(),
            2,
            "the grant row and the authority row: {events:?}"
        );
        assert!(host.check(&member(0), "host-doc-0"));
        sizes.push(events.iter().map(|(_, size)| size).sum::<usize>());
    }
    assert_eq!(
        sizes.first(),
        sizes.last(),
        "an edit's bytes do not grow with the policy"
    );
    Ok(())
}

/// One numbered edit on a host.
type Edit = fn(&Host, usize) -> TestResult;

fn median(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    samples.get(samples.len() / 2).copied().unwrap_or_default()
}

fn spread(samples: &mut [Duration]) -> String {
    let middle = median(samples);
    let (low, high) = (
        samples.first().copied().unwrap_or_default(),
        samples.last().copied().unwrap_or_default(),
    );
    format!("{middle:.2?} [{low:.2?}..{high:.2?}]")
}

#[test]
#[ignore = "a measurement, not a check"]
fn measure_edit_and_check_cost_by_policy_size() -> TestResult {
    let sizes = std::env::var("MYKO_PERMISSIONS_SCALE_SIZES")
        .unwrap_or_else(|_| "1000,10000,100000".into())
        .split(',')
        .map(str::parse)
        .collect::<Result<Vec<usize>, _>>()?;
    let edits = std::env::var("MYKO_PERMISSIONS_SCALE_EDITS")
        .ok()
        .map_or(Ok(20), |value| value.parse::<usize>())?;
    for records in sizes {
        let host = host(records)?;
        println!(
            "records={records} hydrate={:.2?} attach+first-read={:.2?}",
            host.hydrate, host.attach
        );
        let paths: [(&str, Edit); 2] = [("host", Host::host_grant), ("admin", Host::admin_grant)];
        for (path, edit) in paths {
            let (mut edit_times, mut check_times, mut decide_times) = (vec![], vec![], vec![]);
            let mut next_times = vec![];
            let (mut events, mut authority_bytes, mut row_bytes) = (0, 0, 0);
            for index in 0..edits {
                let started = Instant::now();
                edit(&host, index)?;
                edit_times.push(started.elapsed());
                let written = host.written.take();
                events += written.len();
                let authority = bytes(&written, PermissionAuthority::ENTITY_NAME_STATIC);
                authority_bytes += authority;
                row_bytes += written.iter().map(|(_, size)| size).sum::<usize>() - authority;
                // Other members than the one edited: an edit makes every
                // session compile its access again, and the first to ask also
                // waits for whatever is prepared once per policy.
                let started = Instant::now();
                assert!(host.check(&member(1), "doc-1"));
                check_times.push(started.elapsed());
                let started = Instant::now();
                assert!(host.check(&member(2), "doc-2"));
                next_times.push(started.elapsed());
                let started = Instant::now();
                host.decide(&member(1));
                decide_times.push(started.elapsed());
            }
            println!(
                "records={records} path={path} edits={edits} edit={} events/edit={} \
                 authority-bytes/edit={} row-bytes/edit={} first-check-after-edit={} \
                 next-caller-check={} decision={}",
                spread(&mut edit_times),
                events / edits,
                authority_bytes / edits,
                row_bytes / edits,
                spread(&mut check_times),
                spread(&mut next_times),
                spread(&mut decide_times),
            );
        }
    }
    Ok(())
}
