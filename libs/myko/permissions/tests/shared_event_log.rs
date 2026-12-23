//! Hosts that write one event log, as hosts on one Postgres database do.
//!
//! Each host commits against its own view and applies another host's events
//! only when it tails them, through the `apply_logged` the Postgres backend
//! calls. A restarted host loads each row's latest event the way startup does.
//! Holding delivery until every host has committed reproduces a race exactly,
//! so these tests need no database; `shared_postgres` runs the race on one.
#![allow(clippy::panic_in_result_fn)]

mod support;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
};

use myko::{
    event::{MEvent, MEventType},
    item::Eventable,
    server::persister::{PersistError, Persister},
};
use myko_permissions::{
    AUTHORITY_ID, AdminEmail, PermissionAuthorityId, PermissionChange, PermissionPrincipal,
    PermissionPrincipalId, PermissionPrincipalKind,
};
use myko_server::MykoServer;
use support::{Host, ISSUER, OWNER, TestResult, one_principal, owner_administers, role, subject};

/// Every event any host persisted, in the order the database accepted it,
/// with the index of the host that wrote it.
#[derive(Default)]
struct Log(Mutex<Vec<(usize, MEvent)>>);
impl Log {
    fn events(&self) -> Vec<(usize, MEvent)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Principal events the log holds for `name`.
    fn principal_writes(&self, name: &str) -> usize {
        let subject = subject(name);
        self.events()
            .iter()
            .filter(|(_, event)| {
                event.item_type.as_ref() == PermissionPrincipal::ENTITY_NAME_STATIC
                    && event
                        .item
                        .get("subject")
                        .and_then(serde_json::Value::as_str)
                        == Some(subject.as_str())
            })
            .count()
    }
}

struct Writer {
    log: Arc<Log>,
    host: usize,
}
impl Persister for Writer {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.log
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.host, event));
        Ok(())
    }
}

/// A host and how far it has tailed the log.
struct Tailing {
    host: Host,
    log: Arc<Log>,
    tailed: Mutex<usize>,
}

impl std::ops::Deref for Tailing {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.host
    }
}

impl Tailing {
    fn start(log: &Arc<Log>, index: usize) -> TestResult<Self> {
        Self::replaying(log, index, Vec::new(), 0)
    }

    /// A host started after the others: it loads the latest event of every
    /// row, leaving out rows whose latest event deletes them, then tails.
    fn restart(log: &Arc<Log>, index: usize) -> TestResult<Self> {
        let events = log.events();
        let mut latest = BTreeMap::new();
        for (position, (_, event)) in events.iter().enumerate() {
            let id = event
                .item
                .get("id")
                .and_then(serde_json::Value::as_str)
                .ok_or("logged event names no id")?;
            latest.insert((event.item_type.clone(), id.to_owned()), position);
        }
        let mut positions = latest.into_values().collect::<Vec<_>>();
        positions.sort_unstable();
        let snapshot = positions
            .into_iter()
            .filter_map(|position| events.get(position))
            .filter(|(_, event)| event.change_type == MEventType::SET)
            .map(|(_, event)| event.clone())
            .collect();
        Self::replaying(log, index, snapshot, events.len())
    }

    fn replaying(
        log: &Arc<Log>,
        index: usize,
        snapshot: Vec<MEvent>,
        tailed: usize,
    ) -> TestResult<Self> {
        let server = Arc::new(
            MykoServer::builder()
                .with_default_persister(Arc::new(Writer {
                    log: log.clone(),
                    host: index,
                }))
                .build(),
        );
        server.hydrate_snapshot(snapshot)?;
        Ok(Self {
            host: Host::attach(index, server)?,
            log: log.clone(),
            tailed: Mutex::new(tailed),
        })
    }

    /// Apply, in log order, every event other hosts wrote since the last tail.
    fn tail(&self) {
        let events = self.log.events();
        let mut tailed = self.tailed.lock().unwrap_or_else(PoisonError::into_inner);
        for (writer, event) in events.iter().skip(*tailed) {
            if *writer != self.index {
                self.context.apply_logged(event);
            }
        }
        *tailed = events.len();
    }
}

fn tail_all(hosts: &[&Tailing]) {
    for host in hosts {
        host.tail();
    }
}

/// Two hosts on one log whose authority the owner already administers.
fn initialized_pair(log: &Arc<Log>) -> TestResult<(Tailing, Tailing)> {
    let (a, b) = (Tailing::start(log, 0)?, Tailing::start(log, 1)?);
    assert!(a.bootstrap_owner()?);
    b.tail();
    assert_eq!(b.revision()?, 1);
    Ok((a, b))
}

#[tokio::test]
async fn concurrent_first_sign_in_on_two_hosts_records_one_principal() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, b) = initialized_pair(&log)?;

    // Each host admits the same new user before the other's write reaches it.
    a.sign_in("ada").await?;
    b.sign_in("ada").await?;
    tail_all(&[&a, &b]);

    let ada = one_principal(&[&a, &b], "ada")?;
    for host in [&a, &b] {
        assert_eq!(
            host.stored_principals("ada"),
            1,
            "both hosts wrote one record"
        );
    }
    a.grant_read(OWNER, &ada, "launch")?;
    b.tail();
    assert!(a.reads("ada", "launch") && b.reads("ada", "launch"));
    owner_administers(&[&a, &b], || {
        tail_all(&[&a, &b]);
        Ok(())
    })
}

#[tokio::test]
async fn sequential_sign_in_on_a_second_host_reuses_the_principal() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, b) = initialized_pair(&log)?;

    a.sign_in("ada").await?;
    b.tail();
    b.sign_in("ada").await?;
    a.tail();

    let ada = one_principal(&[&a, &b], "ada")?;
    assert_eq!(log.principal_writes("ada"), 1, "only the first host writes");
    a.grant_read(OWNER, &ada, "launch")?;
    b.tail();
    assert!(a.reads("ada", "launch") && b.reads("ada", "launch"));
    owner_administers(&[&a, &b], || {
        tail_all(&[&a, &b]);
        Ok(())
    })
}

#[tokio::test]
async fn a_restarted_host_keeps_the_principal_its_grants_and_the_owner() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, b) = initialized_pair(&log)?;
    a.sign_in("ada").await?;
    b.sign_in("ada").await?;
    tail_all(&[&a, &b]);
    let ada = one_principal(&[&a, &b], "ada")?;
    b.grant_read(OWNER, &ada, "launch")?;
    a.tail();
    drop((a, b));

    let restarted = Tailing::restart(&log, 2)?;
    assert_eq!(one_principal(&[&restarted], "ada")?, ada);
    assert!(restarted.reads("ada", "launch"));
    let writes = log.principal_writes("ada");
    restarted.sign_in("ada").await?;
    assert_eq!(
        log.principal_writes("ada"),
        writes,
        "signing in again after the restart writes nothing"
    );
    owner_administers(&[&restarted], || Ok(()))
}

#[tokio::test]
async fn concurrent_bootstrap_on_two_hosts_records_one_administrator() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, b) = (Tailing::start(&log, 0)?, Tailing::start(&log, 1)?);

    // Both hosts start on the empty database and import their operator's journal.
    assert!(a.bootstrap_owner()?);
    assert!(b.bootstrap_owner()?);
    tail_all(&[&a, &b]);

    let owner = one_principal(&[&a, &b], OWNER)?;
    for host in [&a, &b] {
        assert_eq!(
            host.stored_principals(OWNER),
            1,
            "both hosts wrote one record"
        );
    }
    assert_eq!(a.superadmin()?, owner);
    assert_eq!(b.superadmin()?, owner);
    owner_administers(&[&a, &b], || {
        tail_all(&[&a, &b]);
        Ok(())
    })
}

/// Hosts that recorded a user before principal IDs were derived gave the
/// record a random ID. Hosts started on that log must keep it: signing in on
/// each matches the stored record by issuer and subject and writes nothing,
/// so the user keeps their grants.
#[tokio::test]
async fn sign_in_keeps_a_principal_recorded_before_ids_were_derived() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, b) = initialized_pair(&log)?;
    let recorded = PermissionPrincipalId::from(uuid::Uuid::new_v4().to_string());
    a.administer(
        OWNER,
        vec![PermissionChange::UpsertPrincipal(PermissionPrincipal {
            id: recorded.clone(),
            authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
            issuer: ISSUER.into(),
            subject: subject("ada"),
            kind: PermissionPrincipalKind::User,
            enabled: true,
            name: "ada@example.com".into(),
            email: Some("ada@example.com".into()),
        })],
    )?;
    a.grant_read(OWNER, &recorded, "launch")?;
    drop((a, b));

    let (a, b) = (Tailing::restart(&log, 2)?, Tailing::restart(&log, 3)?);
    a.sign_in("ada").await?;
    b.sign_in("ada").await?;
    tail_all(&[&a, &b]);

    assert_eq!(one_principal(&[&a, &b], "ada")?, recorded);
    assert_eq!(
        log.principal_writes("ada"),
        1,
        "signing in writes no second record"
    );
    assert!(a.reads("ada", "launch") && b.reads("ada", "launch"));
    owner_administers(&[&a, &b], || {
        tail_all(&[&a, &b]);
        Ok(())
    })
}

/// Hosts that recorded a user before principal IDs were derived gave each
/// record a random ID, so a log can already hold two principals for one
/// identity, each with its own grants. That log must load, keep every grant,
/// and admit the owner and the configured superadmin.
#[tokio::test]
async fn a_log_that_already_holds_duplicate_principals_recovers() -> TestResult {
    let log = Arc::new(Log::default());
    let (a, b) = initialized_pair(&log)?;
    let mut recorded = Vec::new();
    for (host, project) in [(&a, "launch"), (&b, "archive")] {
        let id = PermissionPrincipalId::from(uuid::Uuid::new_v4().to_string());
        host.administer(
            OWNER,
            vec![PermissionChange::UpsertPrincipal(PermissionPrincipal {
                id: id.clone(),
                authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                issuer: ISSUER.into(),
                subject: subject("ada"),
                kind: PermissionPrincipalKind::User,
                enabled: true,
                name: "ada@example.com".into(),
                email: Some("ada@example.com".into()),
            })],
        )?;
        host.grant_read(OWNER, &id, project)?;
        recorded.push(id);
    }
    tail_all(&[&a, &b]);
    assert_eq!(log.principal_writes("ada"), 2);

    let ada = one_principal(&[&a, &b], "ada")?;
    assert!(recorded.contains(&ada), "one recorded principal survives");
    for host in [&a, &b] {
        assert!(host.reads("ada", "launch") && host.reads("ada", "archive"));
    }
    a.permissions
        .set_superadmin_email(Some(AdminEmail::new("root@example.com")?));
    a.administer("root", vec![role("by-configured-superadmin")])?;
    b.tail();
    owner_administers(&[&a, &b], || {
        tail_all(&[&a, &b]);
        Ok(())
    })?;

    // Those edits stored the merged policy, so a host started now holds one record.
    let restarted = Tailing::restart(&log, 2)?;
    assert_eq!(one_principal(&[&restarted], "ada")?, ada);
    assert!(restarted.reads("ada", "launch") && restarted.reads("ada", "archive"));
    let stored = restarted
        .context
        .registry
        .get_or_create(PermissionPrincipal::ENTITY_NAME_STATIC);
    for id in recorded.iter().filter(|id| **id != ada) {
        assert!(
            stored.get_value(&Arc::from(id.as_ref())).is_none(),
            "the folded principal is deleted from the log"
        );
    }
    Ok(())
}

/// Groups, memberships and `Deny` rules grant nothing, but logs written while
/// they were offered still hold them. A host restarted from such a log must
/// load the policy whole: a role that also carries a `Deny` rule keeps its
/// allows, and the retired records stay in the document.
#[tokio::test]
#[allow(deprecated)]
async fn a_log_holding_groups_memberships_and_deny_rules_still_loads() -> TestResult {
    use myko_permissions::{
        PermissionEffect, PermissionGrantee, PermissionGroup, PermissionMembership,
        PermissionOverride, PermissionRole, PermissionRoleBinding, PermissionRule,
    };

    let log = Arc::new(Log::default());
    let (a, b) = initialized_pair(&log)?;
    a.sign_in("ada").await?;
    let ada = one_principal(&[&a], "ada")?;
    let authority = || PermissionAuthorityId::from(AUTHORITY_ID);
    let project = support::project::SharedProject::ENTITY_NAME_STATIC;
    let deny = |scope: &str| PermissionRule {
        scope: scope.into(),
        effect: PermissionEffect::Deny,
    };
    a.administer(
        OWNER,
        vec![
            PermissionChange::UpsertRole(PermissionRole {
                id: "viewer".into(),
                authority_id: authority(),
                name: "viewer".into(),
                enabled: true,
                rules: vec![
                    PermissionRule {
                        scope: format!("{project}:read"),
                        effect: PermissionEffect::Allow,
                    },
                    deny(&format!("{project}:write")),
                ],
            }),
            PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
                id: "viewer-ada".into(),
                authority_id: authority(),
                role_id: "viewer".into(),
                grantee: PermissionGrantee::Principal(ada.clone()),
            }),
            PermissionChange::UpsertGroup(PermissionGroup {
                id: "operators".into(),
                authority_id: authority(),
                name: "operators".into(),
                enabled: true,
            }),
            PermissionChange::UpsertMembership(PermissionMembership {
                id: "operators-ada".into(),
                authority_id: authority(),
                principal_id: ada,
                group_id: "operators".into(),
            }),
            PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
                id: "viewer-operators".into(),
                authority_id: authority(),
                role_id: "viewer".into(),
                grantee: PermissionGrantee::Group("operators".into()),
            }),
            PermissionChange::UpsertOverride(PermissionOverride {
                id: "operators-deny".into(),
                authority_id: authority(),
                grantee: PermissionGrantee::Group("operators".into()),
                rule: deny(&format!("{project}:read")),
            }),
        ],
    )?;
    assert!(a.reads("ada", "launch"));
    let revision = a.revision()?;
    drop((a, b));

    let restarted = Tailing::restart(&log, 2)?;
    assert_eq!(restarted.revision()?, revision, "the policy loads whole");
    let document = restarted
        .permissions
        .snapshot()?
        .ok_or("no policy")?
        .document
        .clone();
    assert_eq!(document.groups.len(), 1);
    assert_eq!(document.memberships.len(), 1);
    assert_eq!(
        document
            .roles
            .iter()
            .find(|role| role.id.as_ref() == "viewer")
            .map(|role| role.rules.len()),
        Some(2),
        "the role keeps its allow beside the retired deny"
    );
    assert!(
        restarted.reads("ada", "launch"),
        "allows still apply; deny rules and group overrides have no effect"
    );
    owner_administers(&[&restarted], || Ok(()))
}
