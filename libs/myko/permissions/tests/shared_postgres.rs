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
