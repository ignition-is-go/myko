//! A node that a thread steps beside work of its own.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{
    Handle, Outcome, Station, endpoint, opening, same, scratch, slow_disk, station, until,
    with_store,
};
use myko_iroh::{Error, Options, Peering};
use myko_journal::JournalError;
use myko_peer::About;
use myko_proof_slice::relaxed;

const MOST: Duration = Duration::from_secs(30);

/// A thread that sleeps too long answers nobody, so each test has an end.
fn ends(test: impl Future<Output = Outcome>) -> impl Future<Output = Outcome> {
    let test = tokio::time::timeout(MOST.saturating_mul(3), Box::pin(test));
    async move { test.await? }
}

async fn connect(from: &Station, to: &Station) -> Outcome {
    to.handle.name(from.key(), About::Everything).await?;
    let address = to.address()?;
    from.handle
        .dial(to.key(), address, About::Everything)
        .await?;
    Ok(())
}

/// The clock of these nodes ticks once in a minute. So all that happens here
/// happens since the network wakes the thread.
#[tokio::test(flavor = "multi_thread")]
async fn the_network_wakes_the_thread() -> Outcome {
    ends(async {
        let folder = scratch()?;
        let rare = Options {
            tick_ms: 60_000,
            ..Options::default()
        };
        let (one, _) = with_store(folder.path(), 0, rare.clone()).await?;
        let (other, store) = with_store(folder.path(), 1, rare).await?;
        let (_, project) = one.found(2).await?;
        other.want(&[project]).await?;
        connect(&other, &one).await?;
        until("the project is there", MOST, || {
            same([&one, &other], project, 0)
        })
        .await?;
        for count in 1..=20 {
            let draft = relaxed(&format!("note {count}"), "title", b"1");
            let draft = draft.map_err(|error| error.to_string())?;
            let (written, _) = store
                .run(move |hub| hub.local(|node| node.write(project, draft)))
                .await?;
            written??;
            until("it shows", MOST, || same([&one, &other], project, count)).await?;
        }
        one.stop().await?;
        other.stop().await
    })
    .await
}

/// The thread always has more of its own to do, and its disk is slow. The peer
/// has its part of each round, and the thread has its own in each.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_that_never_rests_hears_its_peers() -> Outcome {
    const MANY: usize = 3_000;
    ends(async {
        let folder = scratch()?;
        let one = station(folder.path(), 0, 0, Options::default()).await?;
        let (_, project) = one.found(2).await?;
        one.handle
            .with(move |node| -> Outcome {
                for note in 0..MANY {
                    let draft = relaxed(&format!("note {note}"), "title", &[7; 500]);
                    node.write(project, draft.map_err(|error| error.to_string())?)?;
                }
                Ok(())
            })
            .await??;
        slow_disk(folder.path(), 2)?;
        let (busy, store) = with_store(folder.path(), 1, Options::default()).await?;
        busy.want(&[project]).await?;
        let is_over = Arc::new(AtomicBool::new(false));
        let mut tasks = tokio::task::JoinSet::new();
        // Two, so that one waits while the other is done.
        for _ in 0..2 {
            let (store, is_over) = (store.clone(), Arc::clone(&is_over));
            tasks.spawn(async move {
                let mut longest = Duration::ZERO;
                let mut count = 0_u32;
                while !is_over.load(Ordering::Relaxed) {
                    let ((), took) = store
                        .run(|_| std::thread::sleep(Duration::from_millis(1)))
                        .await?;
                    longest = longest.max(took);
                    count = count.saturating_add(1);
                }
                Outcome::Ok((longest, count))
            });
        }
        connect(&busy, &one).await?;
        until("the copy is whole", MOST, || {
            same([&one, &busy], project, MANY)
        })
        .await?;
        is_over.store(true, Ordering::Relaxed);
        while let Some(ran) = tasks.join_next().await {
            let (longest, count) = ran??;
            assert!(count > 10, "{count} pieces of work");
            assert!(longest < Duration::from_secs(5), "{longest:?}");
        }
        one.stop().await?;
        busy.stop().await
    })
    .await
}

/// What a piece of work wrote is on the disk when the round is over. The disk
/// breaks, and the next round says that.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_stores_what_was_written_in_it() -> Outcome {
    ends(async {
        let folder = scratch()?;
        let (one, store) = with_store(folder.path(), 0, Options::default()).await?;
        let (_, project) = one.found(1).await?;
        let write = |id: &str| -> Outcome<_> {
            let draft = relaxed(id, "title", b"1").map_err(|error| error.to_string())?;
            Ok(move |hub: &mut common::TestHub| hub.local(|node| node.write(project, draft)))
        };
        let (written, _) = store.run(write("a")?).await?;
        written??;
        common::break_disk(folder.path())?;
        let (written, _) = store.run(write("b")?).await?;
        assert!(!matches!(written, Ok(Ok(_))));
        let (stopped, _) = store.run(|hub| hub.stopped().is_some()).await?;
        assert!(stopped);
        let failed = one.handle.peers().await;
        assert!(matches!(failed, Err(Error::Stopped(_))), "{failed:?}");
        one.stop().await?;
        std::fs::remove_file(folder.path().join("broken-disk"))?;
        // It was closed, so it can be opened again.
        let again = station(folder.path(), 0, 0, Options::default()).await?;
        let (listed, _, _) = again.answers(project).await?;
        assert_eq!(listed, 1);
        again.stop().await
    })
    .await
}

/// The caller's work panics, and the caller goes on. What the peers had sent until
/// then is heard in the next round, so none of them waits for an answer that never
/// comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_that_is_caught_loses_nothing_that_arrived() -> Outcome {
    ends(async {
        let folder = scratch()?;
        let peer = station(folder.path(), 1, 0, Options::default()).await?;
        let endpoint = endpoint(0, 0).await?;
        let open = opening(folder.path(), 0);
        let runtime = tokio::runtime::Handle::current();
        let (sender, made) = tokio::sync::oneshot::channel();
        let used = endpoint.clone();
        let thread = std::thread::spawn(move || {
            let entered = runtime.enter();
            let stepped = Peering::stepped(used, Options::default(), || (), open);
            drop(entered);
            let Ok((handle, mut node)) = stepped else {
                return;
            };
            sender.send(handle).ok();
            loop {
                // Whatever arrives does so before the work that fails.
                std::thread::sleep(node.rest().min(Duration::from_millis(1)));
                let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    node.step(|_| std::panic::resume_unwind(Box::new(())))
                }));
                assert!(failed.is_err());
                if node.step(|_| ()).is_over {
                    return;
                }
            }
        });
        let one = Station {
            number: 0,
            handle: made.await?,
            router: iroh::protocol::Router::builder(endpoint).spawn(),
        };
        let (_, project) = one.found(2).await?;
        for note in 0..20 {
            one.write(project, &format!("note {note}"), b"1").await?;
        }
        peer.want(&[project]).await?;
        one.handle.name(peer.key(), About::Everything).await?;
        peer.handle.name(one.key(), About::Everything).await?;
        let stations = [&one, &peer];
        one.handle
            .dial(peer.key(), peer.address()?, About::Everything)
            .await?;
        until("the copy is whole", Duration::from_secs(10), || {
            same(stations, project, 20)
        })
        .await?;
        peer.stop().await?;
        one.stop().await?;
        thread.join().map_err(|_| "the thread failed")?;
        Ok(())
    })
    .await
}

/// A thread that ends takes the node with it, and nobody waits for it forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_stepper_that_is_dropped_closes_the_node() -> Outcome {
    let folder = scratch()?;
    let endpoint = endpoint(0, 0).await?;
    let open = opening(folder.path(), 0);
    let runtime = tokio::runtime::Handle::current();
    let (sender, given) = tokio::sync::oneshot::channel();
    let used = endpoint.clone();
    let thread = std::thread::spawn(move || {
        let entered = runtime.enter();
        let made = Peering::stepped(used, Options::default(), || (), open);
        drop(entered);
        if let Ok((handle, mut node)) = made {
            // It is asked something that it never comes to.
            assert!(!node.step(|_| ()).is_over);
            let late: Handle = handle.clone();
            sender.send(handle).ok();
            while node.rest() > Duration::ZERO {
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(late);
        }
    });
    let handle = given.await?;
    let waited = tokio::time::timeout(MOST, handle.with(|_| ())).await?;
    assert_eq!(waited, Err(Error::Closed));
    tokio::time::timeout(MOST, handle.stop()).await?;
    assert_eq!(handle.peers().await.map(drop), Err(Error::Closed));
    thread.join().map_err(|_| "the thread failed")?;
    let failed = tokio::task::spawn_blocking({
        let runtime = tokio::runtime::Handle::current();
        move || {
            let _entered = runtime.enter();
            let open = |_, _| -> Result<common::TestHub, _> { Err(JournalError("no".into())) };
            Peering::stepped(endpoint, Options::default(), || (), open).err()
        }
    });
    let failed = failed.await?;
    assert_eq!(failed, Some(Error::Stopped(JournalError("no".into()))));
    Ok(())
}
