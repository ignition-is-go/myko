//! Two hosts on one Postgres database, each tailing the other's events through
//! the real backend. These need a database: run them with
//! `cargo flux run test-permissions-postgres`, which starts a throwaway server,
//! or set `MYKO_PERMISSIONS_TEST_POSTGRES` and pass `--ignored`.
#![allow(clippy::panic_in_result_fn)]

mod support;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use myko::item::Eventable;
use myko_permissions::{
    AUTHORITY_ID, PermissionAuthorityId, PermissionChange, PermissionGrantee,
    PermissionPrincipalId, PermissionRoleBinding, SUPERADMIN_ROLE_ID,
};
use myko_server::{MykoServer, postgres::PostgresConfig};
use support::{Host, OWNER, TestResult, one_principal, owner_administers};

pub mod marker {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;

    /// Written after a host's other writes. A host applies the log in order,
    /// so once it holds another host's marker it holds everything before it.
    #[myko::myko_item]
    pub struct DeliveryMarker {
        pub writer: String,
    }
}
use marker::DeliveryMarker;

const DELIVERY_LIMIT: Duration = Duration::from_secs(15);

/// A fresh event table on the configured database, so each test starts empty.
fn database() -> TestResult<PostgresConfig> {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    Ok(PostgresConfig {
        url: std::env::var("MYKO_PERMISSIONS_TEST_POSTGRES")?,
        table: format!("permission_events_{suffix}"),
        channel: format!("permission_updates_{suffix}"),
    })
}

/// A host that has loaded the database's log, as one does at startup.
async fn start(index: usize, database: &PostgresConfig) -> TestResult<Host> {
    let server = Arc::new(
        MykoServer::builder()
            .with_postgres(database.clone())
            .build(),
    );
    let loading = server.clone();
    tokio::task::spawn_blocking(move || loading.init_postgres_and_wait(DELIVERY_LIMIT)).await??;
    Host::attach(index, server)
}

/// Wait until every host has applied every other host's writes so far.
fn deliver(hosts: &[&Host]) -> TestResult {
    let mut markers = Vec::new();
    for host in hosts {
        let id = format!("{}-{}", host.index, uuid::Uuid::new_v4());
        host.context.set(&DeliveryMarker {
            id: id.clone().into(),
            writer: host.index.to_string(),
        })?;
        markers.push((host.index, Arc::<str>::from(id)));
    }
    let deadline = Instant::now()
        .checked_add(DELIVERY_LIMIT)
        .ok_or("deadline overflows")?;
    for host in hosts {
        let held = host
            .context
            .registry
            .get_or_create(DeliveryMarker::ENTITY_NAME_STATIC);
        for (writer, id) in &markers {
            while *writer != host.index && held.get_value(id).is_none() {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "host {} never received host {writer}'s writes",
                        host.index
                    )
                    .into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    Ok(())
}

/// Two hosts on one fresh database whose authority the owner already administers.
async fn initialized_pair() -> TestResult<(PostgresConfig, Host, Host)> {
    let database = database()?;
    let (a, b) = (start(0, &database).await?, start(1, &database).await?);
    assert!(a.bootstrap_owner()?);
    deliver(&[&a, &b])?;
    assert_eq!(b.revision()?, 1);
    Ok((database, a, b))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_PERMISSIONS_TEST_POSTGRES"]
async fn concurrent_first_sign_in_on_two_hosts_records_one_principal() -> TestResult {
    let (_, a, b) = initialized_pair().await?;

    // Back to back, each host admits the user before the other's write can arrive.
    a.sign_in("ada").await?;
    b.sign_in("ada").await?;
    deliver(&[&a, &b])?;

    let ada = one_principal(&[&a, &b], "ada")?;
    for host in [&a, &b] {
        assert_eq!(
            host.stored_principals("ada"),
            1,
            "both hosts wrote one record"
        );
    }
    a.grant_read(OWNER, &ada, "launch")?;
    deliver(&[&a, &b])?;
    assert!(a.reads("ada", "launch") && b.reads("ada", "launch"));
    owner_administers(&[&a, &b], || deliver(&[&a, &b]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_PERMISSIONS_TEST_POSTGRES"]
async fn sequential_sign_in_on_a_second_host_reuses_the_principal() -> TestResult {
    let (_, a, b) = initialized_pair().await?;

    a.sign_in("ada").await?;
    deliver(&[&a, &b])?;
    let first = one_principal(&[&a, &b], "ada")?;
    b.sign_in("ada").await?;
    deliver(&[&a, &b])?;

    assert_eq!(one_principal(&[&a, &b], "ada")?, first);
    b.grant_read(OWNER, &first, "launch")?;
    deliver(&[&a, &b])?;
    assert!(a.reads("ada", "launch") && b.reads("ada", "launch"));
    owner_administers(&[&a, &b], || deliver(&[&a, &b]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_PERMISSIONS_TEST_POSTGRES"]
async fn a_restarted_host_keeps_the_principal_its_grants_and_the_owner() -> TestResult {
    let (database, a, b) = initialized_pair().await?;
    a.sign_in("ada").await?;
    b.sign_in("ada").await?;
    deliver(&[&a, &b])?;
    let ada = one_principal(&[&a, &b], "ada")?;
    b.grant_read(OWNER, &ada, "launch")?;
    deliver(&[&a, &b])?;
    drop((a, b));

    let restarted = start(2, &database).await?;
    assert_eq!(one_principal(&[&restarted], "ada")?, ada);
    assert!(restarted.reads("ada", "launch"));
    restarted.sign_in("ada").await?;
    assert_eq!(one_principal(&[&restarted], "ada")?, ada);
    owner_administers(&[&restarted], || Ok(()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_PERMISSIONS_TEST_POSTGRES"]
async fn concurrent_bootstrap_on_two_hosts_records_one_administrator() -> TestResult {
    let database = database()?;
    let (a, b) = (start(0, &database).await?, start(1, &database).await?);

    // Both hosts start on the empty database and import their operator's journal.
    // The log takes the first import; the second finds that policy there.
    assert_eq!(
        [a.bootstrap_owner()?, b.bootstrap_owner()?],
        [true, false],
        "one host imports"
    );
    deliver(&[&a, &b])?;

    let owner = one_principal(&[&a, &b], OWNER)?;
    for host in [&a, &b] {
        assert_eq!(
            host.stored_principals(OWNER),
            1,
            "both hosts hold one record"
        );
    }
    assert_eq!(a.superadmin()?, owner);
    assert_eq!(b.superadmin()?, owner);
    owner_administers(&[&a, &b], || deliver(&[&a, &b]))
}

fn binding(id: &str, principal: &PermissionPrincipalId) -> PermissionChange {
    PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
        id: id.into(),
        authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
        role_id: SUPERADMIN_ROLE_ID.into(),
        grantee: PermissionGrantee::Principal(principal.clone()),
    })
}

fn administrators(host: &Host) -> TestResult<usize> {
    Ok(host
        .permissions
        .snapshot()?
        .ok_or("no policy")?
        .document
        .bindings
        .iter()
        .filter(|binding| binding.role_id.as_ref() == SUPERADMIN_ROLE_ID)
        .count())
}

/// Each host removes another of the last two administrators at the same
/// moment. Each host's own check finds the other one still bound, so only the
/// log can refuse the second removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MYKO_PERMISSIONS_TEST_POSTGRES"]
async fn two_hosts_removing_the_last_two_administrators_at_once_leave_one() -> TestResult {
    let (_, a, b) = initialized_pair().await?;
    a.sign_in("ada").await?;
    deliver(&[&a, &b])?;
    let (owner, ada) = (
        one_principal(&[&a, &b], OWNER)?,
        one_principal(&[&a, &b], "ada")?,
    );

    for round in 0..8 {
        // The bootstrap binding goes in the first round, so the two named here are the last.
        let bound = a.permissions.snapshot()?.ok_or("no policy")?;
        let bound = &bound.document.bindings;
        // Whoever the last round left administers this one.
        let survivor = if bound
            .iter()
            .any(|binding| binding.id.as_ref() == "ada-administers")
        {
            "ada"
        } else {
            OWNER
        };
        let mut changes = bound
            .iter()
            .filter(|binding| !binding.id.ends_with("-administers"))
            .map(|binding| PermissionChange::DeleteRoleBinding(binding.id.clone()))
            .collect::<Vec<_>>();
        changes.extend([
            binding("owner-administers", &owner),
            binding("ada-administers", &ada),
        ]);
        a.administer(survivor, changes)?;
        deliver(&[&a, &b])?;
        assert_eq!((administrators(&a)?, administrators(&b)?), (2, 2));

        let start = std::sync::Barrier::new(2);
        let remove = |host: &Host, id: &str| {
            start.wait();
            host.administer(OWNER, vec![PermissionChange::DeleteRoleBinding(id.into())])
                .map_err(|error| error.to_string())
        };
        let (from_a, from_b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| remove(&a, "ada-administers"));
            let second = scope.spawn(|| remove(&b, "owner-administers"));
            (first.join(), second.join())
        });
        let outcomes = [
            from_a.map_err(|_| "host a panicked")?,
            from_b.map_err(|_| "host b panicked")?,
        ];
        deliver(&[&a, &b])?;

        let refused = outcomes
            .iter()
            .filter_map(|outcome| outcome.as_ref().err())
            .collect::<Vec<_>>();
        let [refusal] = refused.as_slice() else {
            return Err(format!("round {round}: one removal lands, got {outcomes:?}").into());
        };
        assert!(
            refusal.contains("revision conflict") || refusal.contains("administrator"),
            "round {round}: {refusal}"
        );
        assert_eq!(
            (administrators(&a)?, administrators(&b)?),
            (1, 1),
            "round {round}: one administrator is left on every host"
        );
        assert_eq!(a.revision()?, b.revision()?);
    }
    Ok(())
}
