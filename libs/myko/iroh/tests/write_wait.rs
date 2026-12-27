//! How long the program's own writes wait while a peer walks everything, or asks
//! for as much as one ask can hold. It says and asserts nothing, so it is run by
//! hand, in release: `cargo test --release -p myko-iroh --test write_wait --
//! --ignored --nocapture --test-threads 1`. With `MYKO_STORE=1` the writes are those of a
//! thread that has a store too and steps the node.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::panic_in_result_fn,
    clippy::print_stdout
)]

mod common;

use std::time::{Duration, Instant};

use common::{Outcome, Station, Store, TestHub, same, scratch, station, until, with_store};
use iroh::EndpointAddr;
use myko_entry::{Ask, Part, Root, Subject};
use myko_iroh::Options;
use myko_peer::{About, kind};
use myko_proof_slice::{note, relaxed};

const MOST: Duration = Duration::from_secs(120);
const NOTES: usize = 20_000;
const LONG: usize = 60 << 20;

/// Writes once in a millisecond until `work` is over. Says how long the writes
/// took.
async fn beside(
    name: &str,
    one: &Station,
    store: Option<&Store>,
    root: Root,
    work: impl Future<Output = Outcome<String>>,
) -> Outcome {
    let begun = Instant::now();
    // What was there before is not of this.
    let _before = one.handle.load();
    let mut work = Box::pin(work);
    let mut took = Vec::new();
    let said = loop {
        let write = async {
            let since = Instant::now();
            if let Some(store) = store {
                let draft = relaxed("mine", "title", b"1").map_err(|error| error.to_string())?;
                let write = move |hub: &mut TestHub| hub.local(|node| node.write(root, draft));
                store.run(write).await?.0??;
            } else {
                one.write(root, "mine", b"1").await?;
            }
            let waited = since.elapsed();
            tokio::time::sleep(Duration::from_millis(1)).await;
            Outcome::Ok(waited)
        };
        tokio::pin!(write);
        let ended = tokio::select! {
            said = &mut work => Some(said?),
            waited = &mut write => {
                took.push(waited?);
                None
            }
        };
        if let Some(said) = ended {
            // The write that is under way waits for the same.
            took.push(write.await?);
            break said;
        }
    };
    took.sort_unstable();
    let load = one.handle.load();
    let at = |part: usize| {
        took.get(took.len().saturating_mul(part) / 100)
            .or_else(|| took.last())
    };
    println!(
        "{name}: {} writes in {:?}, half of them within {:?}, 99 of 100 within {:?}, \
         the longest took {:?}{said}, {load:?}",
        took.len(),
        begun.elapsed(),
        at(50).ok_or("none")?,
        at(99).ok_or("none")?,
        took.last().ok_or("none")?,
    );
    Ok(())
}

fn long_ask(root: Root) -> Vec<u8> {
    let one = |at: usize| Part::subject(&note(), &Subject::Entity(format!("other {at:07}").into()));
    let each = Part::size_all(&[one(1)]);
    Ask::Entries {
        root,
        bare: false,
        after: None,
        until: None,
        tips: Vec::new(),
        parts: (0..LONG / each).map(one).collect(),
    }
    .encode()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measures"]
async fn a_write_beside_a_peer() -> Outcome {
    let folder = scratch()?;
    let begun = Instant::now();
    let (one, store) = if std::env::var_os("MYKO_STORE").is_some() {
        let (one, store) = with_store(folder.path(), 0, Options::default()).await?;
        (one, Some(store))
    } else {
        (
            station(folder.path(), 0, 0, Options::default()).await?,
            None,
        )
    };
    let store = store.as_ref();
    let (_, project) = one.found(2).await?;
    one.handle
        .with(move |node| -> Outcome {
            for at in 0..NOTES {
                let draft = relaxed(&format!("note {at}"), "title", &[7; 200]);
                node.write(project, draft.map_err(|error| error.to_string())?)?;
            }
            Ok(())
        })
        .await??;
    println!(
        "{NOTES} notes in {:?}, {:?}",
        begun.elapsed(),
        one.handle.load()
    );
    let still = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        Ok(String::new())
    };
    beside("nobody", &one, store, project, still).await?;
    let peer = station(folder.path(), 1, 0, Options::default()).await?;
    peer.want(&[project]).await?;
    let address: EndpointAddr = one.address()?;
    let key = one.key();
    one.handle.name(peer.key(), About::Everything).await?;
    peer.handle.dial(key, address, About::Everything).await?;
    let walks = async {
        // It is the copy that is waited for. The writes go on meanwhile.
        until("the copy", MOST, || async {
            Ok(peer.answers(project).await?.0 > NOTES)
        })
        .await?;
        Ok(String::new())
    };
    beside("a walk of everything", &one, store, project, walks).await?;
    until("all of it", MOST, || {
        same([&one, &peer], project, NOTES + 1)
    })
    .await?;
    let ask = long_ask(project);
    let asks = async {
        let given = peer.handle.ask(key, kind::WALK, ask).await?;
        Ok(format!(", answered {}", given.is_some()))
    };
    beside("an ask of 60 MiB", &one, store, project, asks).await?;
    peer.stop().await?;
    one.stop().await
}
