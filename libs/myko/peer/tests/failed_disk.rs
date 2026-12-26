//! A hub on a journal in a file, with a disk that fails at each step in turn.
//! What a peer was told must be in the file when it is opened again.

#![allow(clippy::panic_in_result_fn, clippy::print_stdout)]

mod common;

use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
};

use common::{Dice, Outcome, given_in, ids_in, options};
use myko_entry::{
    EntryId, FoundPrincipal, Keypair, Member, Millis, NodeId, NodeList, Part, Root, Signer as _,
    WallTime,
};
use myko_journal::{Journal, MemoryJournal};
use myko_journal_redb::{Options as FileOptions, RedbJournal, StorageBackend};
use myko_node::{Build, Clock, Entropy, Env, Identity, Node};
use myko_peer::{About, Hub, LinkId, Out};
use myko_proof_slice::{EVERY_ROLE, note, relaxed};

#[derive(Debug, Default)]
struct Platter {
    bytes: Vec<u8>,
    /// Writes and flushes that still work before one fails. `None` for all.
    left: Option<u32>,
    failed: bool,
}

/// A disk that fails one step and works again after it.
#[derive(Debug, Clone, Default)]
struct Disk(Arc<Mutex<Platter>>);

impl Disk {
    fn with<T>(&self, work: impl FnOnce(&mut Platter) -> T) -> T {
        work(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn step(&self) -> io::Result<()> {
        self.with(|platter| {
            let fails = platter.left == Some(0);
            platter.left = platter.left.and_then(|left| left.checked_sub(1));
            platter.failed |= fails;
            if fails {
                Err(io::Error::other("the disk failed"))
            } else {
                Ok(())
            }
        })
    }
}

fn place(offset: u64, length: usize) -> io::Result<std::ops::Range<usize>> {
    let start = usize::try_from(offset).map_err(io::Error::other)?;
    Ok(start..start.saturating_add(length))
}

impl StorageBackend for Disk {
    fn len(&self) -> io::Result<u64> {
        self.with(|platter| u64::try_from(platter.bytes.len()).map_err(io::Error::other))
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let place = place(offset, out.len())?;
        self.with(|platter| {
            let from = platter
                .bytes
                .get(place)
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            out.copy_from_slice(from);
            Ok(())
        })
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.step()?;
        let len = usize::try_from(len).map_err(io::Error::other)?;
        self.with(|platter| platter.bytes.resize(len, 0));
        Ok(())
    }
    fn sync_data(&self) -> io::Result<()> {
        self.step()
    }
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.step()?;
        let place = place(offset, data.len())?;
        self.with(|platter| {
            let into = platter
                .bytes
                .get_mut(place)
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            into.copy_from_slice(data);
            Ok(())
        })
    }
}

struct Still(u64);

impl Clock for Still {
    fn now(&self) -> WallTime {
        WallTime(self.0)
    }
}

struct Random(Dice);

impl Entropy for Random {
    fn fill(&mut self, bytes: &mut [u8]) {
        for byte in bytes {
            *byte = self.0.roll().to_be_bytes()[0];
        }
    }
}

fn key(seed: u8) -> Keypair {
    Keypair::from_seed(&[seed; 32])
}

fn env(seed: u8, opened: u8) -> Env {
    Env {
        clock: Box::new(Still(u64::from(opened))),
        entropy: Box::new(Random(Dice(u64::from(seed) << 8 | u64::from(opened)))),
    }
}

fn hub<J: Journal>(seed: u8, journal: J, opened: u8) -> Outcome<Hub<J, Keypair>> {
    let env = env(seed, opened);
    let build = Build::opaque().reading("proof-slice-notes", 9);
    let identity = Identity::first(key(seed));
    let mut hub = Hub::open(identity, journal, build, env, options(), [opened; 16])?;
    hub.name(key(3_u8.saturating_sub(seed)).public(), About::Everything);
    Ok(hub)
}

fn file(disk: &Disk) -> Outcome<RedbJournal> {
    Ok(RedbJournal::open_backend(
        disk.clone(),
        FileOptions::default(),
    )?)
}

/// Passes frames both ways until none is left. Answers whether the second hub
/// still runs, and adds what it told to `told`.
fn talk<A: Journal, B: Journal>(
    one: &mut Hub<A, Keypair>,
    two: &mut Hub<B, Keypair>,
    told: &mut Vec<EntryId>,
) -> bool {
    let link = LinkId(1);
    loop {
        let mut quiet = true;
        for out in one.release(1).out {
            if let Out::Send(_, channel, bytes) = out {
                quiet = false;
                one.sent(link, channel);
                two.received(link, channel, &bytes, 1);
            }
        }
        let released = two.release(1);
        for out in &released.out {
            if let Out::Send(_, channel, bytes) = out {
                quiet = false;
                two.sent(link, *channel);
                one.received(link, *channel, bytes, 1);
                // Asked now, since a node that stopped answers nothing.
                let named = ids_in(bytes).into_iter().chain(given_in(bytes));
                told.extend(named.filter(|id| matches!(two.node().standing_of(id), Ok(Some(_)))));
            }
        }
        if two.stopped().is_some() {
            assert!(released.out.iter().all(|out| matches!(out, Out::Close(..))));
            return false;
        }
        if quiet {
            return true;
        }
    }
}

fn member(seed: u8) -> Member {
    let key = key(seed).public();
    Member {
        node: NodeId::of_first_key(&key),
        key,
        roles: EVERY_ROLE,
    }
}

#[test]
fn what_was_told_is_in_the_file_after_any_failure() -> Outcome {
    let (mut failures, mut named) = (0_u32, 0_usize);
    for step in 0.. {
        let disk = Disk::default();
        let mut one = hub(1, MemoryJournal::default(), 1)?;
        let mut two = hub(2, file(&disk)?, 1)?;
        let founding = FoundPrincipal {
            nodes: NodeList::new(vec![member(1), member(2)])?,
            recovery: Vec::new(),
            undo_window: Millis(0),
        };
        let (owner, _) = one.local(|node| node.found_principal(founding))??;
        let (project, _) = one.local(|node| node.found_thing(owner, note()))??;
        let root = Root::Thing(project);
        for wanted in [Root::Principal(owner), root] {
            one.local(|node| node.want(wanted, [Part::All]))??;
            two.local(|node| node.want(wanted, [Part::All]))??;
        }
        let mut told = Vec::new();
        let mut written: Vec<EntryId> = Vec::new();
        two.attach(LinkId(1), [5; 32], None, None, 1);
        one.attach(LinkId(1), [5; 32], None, Some(key(2).public()), 1);
        disk.with(|platter| platter.left = Some(step));
        let mut runs = talk(&mut one, &mut two, &mut told);
        for value in [b"first", b"other"] {
            if !runs {
                break;
            }
            let draft = relaxed("a", "title", value)?;
            one.local(|node| node.write_seen(root, draft))??;
            runs = talk(&mut one, &mut two, &mut told);
            let draft = relaxed("b", "title", value)?;
            if let Ok(entry) = two.local(|node| node.write_seen(root, draft)) {
                written.push(entry?.header().id());
            }
            runs = runs && talk(&mut one, &mut two, &mut told);
        }
        let failed = disk.with(|platter| {
            platter.left = None;
            platter.failed
        });
        assert_eq!(failed, !runs, "step {step}: a failure went unseen");
        assert!(!failed || two.local(|_| ()).is_err(), "step {step}");
        let held: Vec<EntryId> = told.iter().copied().chain(written).collect();
        named = named.saturating_add(held.len());
        drop(two);

        let mut two = hub(2, file(&disk)?, 2)?;
        for id in held {
            assert!(
                two.node().journal().entry(&id)?.is_some(),
                "step {step}: {id} was told and is not in the file"
            );
        }
        // It goes on from what is there, and forks nothing.
        for wanted in [Root::Principal(owner), root] {
            two.local(|node| node.want(wanted, [Part::All]))??;
        }
        one.closed(LinkId(1), 1);
        two.attach(LinkId(1), [6; 32], None, None, 1);
        one.attach(LinkId(1), [6; 32], None, Some(key(2).public()), 1);
        assert!(talk(&mut one, &mut two, &mut told), "step {step}");
        let draft = relaxed("c", "title", b"again")?;
        two.local(|node| node.write_seen(root, draft))??;
        assert!(talk(&mut one, &mut two, &mut told), "step {step}");
        assert_eq!(
            one.node().newest_digest(&root)?,
            two.node().newest_digest(&root)?,
            "step {step}"
        );
        assert_eq!(two.node().journal().forks()?, Vec::new(), "step {step}");
        assert_eq!(one.node().journal().forks()?, Vec::new(), "step {step}");
        if !failed {
            break;
        }
        failures = failures.saturating_add(1);
    }
    println!("{failures} failed steps, {named} entries told or written before them");
    assert!(failures > 20, "the disk hardly failed");
    assert!(named > 0, "nothing was told");
    Ok(())
}

#[test]
fn a_node_saw_nobody_that_it_could_not_note() -> Outcome {
    let peer = key(1).public();
    let mut failures = 0_u32;
    for step in 0.. {
        let disk = Disk::default();
        let open = |opened| -> Outcome<_> {
            let identity = Identity::first(key(2));
            let build = Build::opaque();
            Ok(Node::open(identity, file(&disk)?, build, env(2, opened))?)
        };
        let mut node = open(1)?;
        disk.with(|platter| platter.left = Some(step));
        let noted = node.saw([peer]);
        disk.with(|platter| platter.left = None);
        assert_eq!(
            node.last_seen().is_ok_and(|seen| seen.contains_key(&peer)),
            noted.is_ok(),
            "step {step}"
        );
        drop(node);
        if noted.is_ok() {
            assert_eq!(open(2)?.last_seen()?.get(&peer), Some(&WallTime(1)));
            break;
        }
        failures = failures.saturating_add(1);
    }
    assert!(failures > 0, "the disk never failed");
    Ok(())
}
