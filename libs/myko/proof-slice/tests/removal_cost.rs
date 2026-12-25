//! What removals cost a node that holds the work they withdraw. A
//! measurement, run by hand with `--ignored --nocapture` on a release build.

#![allow(clippy::panic_in_result_fn)]

use std::time::Instant;

use myko_entry::{
    Content, DecisionId, Entry, EntryId, Link, Place, Receipt, Removal, Removed, Statement,
    WallTime,
};
use myko_proof_slice::{Outcome, Who, World, head_of, relaxed};

struct Bench {
    w: World,
    granter: Who,
    guest: Who,
    reader: Who,
}

fn bench() -> Outcome<Bench> {
    let (mut w, [granter, _, reader]) = World::trio()?;
    w.mesh.unaudited = true;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    Ok(Bench {
        w,
        granter,
        guest,
        reader,
    })
}

impl Bench {
    fn grant_with_writes(&mut self, writes: u64) -> Outcome<(Entry, Entry)> {
        let project = self.w.project;
        let grant = self
            .w
            .mesh
            .grant(self.granter, project, self.guest, "note")?;
        self.w.mesh.deliver(self.reader, &grant)?;
        let mut first = None;
        for number in 0..writes {
            let draft = relaxed("note", "title", &number.to_be_bytes())?;
            let write = self
                .w
                .mesh
                .write_under(self.guest, &grant, project, &draft)?;
            self.w.mesh.deliver(self.reader, &write)?;
            first.get_or_insert(write);
        }
        Ok((grant, first.ok_or("a write")?))
    }

    fn remove(&mut self, grant: &Entry, last: Option<&Entry>) -> Outcome<Entry> {
        let last = last.map(head_of).transpose()?.into_iter().collect();
        let removal = Removal::new(Removed::Statement(grant.header().id()), last)
            .ok_or("a removal names each chain once")?;
        let project = self.w.project;
        let node = self.w.mesh.node_mut(self.granter)?;
        Ok(node.state(project, Statement::Removal(removal))?)
    }

    fn time(&mut self, what: &str, removals: &[Entry]) -> Outcome {
        let judged = self.w.mesh.node(self.reader)?.judgments();
        let start = Instant::now();
        for removal in removals {
            self.w.mesh.deliver(self.reader, removal)?;
        }
        println!(
            "{what}: {} removals in {:?}, {} judgments",
            removals.len(),
            start.elapsed(),
            self.w
                .mesh
                .node(self.reader)?
                .judgments()
                .saturating_sub(judged)
        );
        Ok(())
    }
}

#[test]
#[ignore = "a measurement"]
fn what_removals_cost_a_reader() -> Outcome {
    let mut b = bench()?;
    let mut removals = Vec::new();
    for _ in 0..1_000 {
        let (grant, _) = b.grant_with_writes(1)?;
        removals.push(b.remove(&grant, None)?);
    }
    b.time("one of each of 1,000 grants", &removals)?;
    for names in [false, true] {
        let mut b = bench()?;
        let (grant, first) = b.grant_with_writes(300)?;
        for _ in 0..3 {
            let receipt = b.w.mesh.receipt(b.reader, b.w.project)?;
            b.w.mesh.deliver(b.granter, &receipt)?;
        }
        let mut removals = Vec::new();
        for _ in 0..300 {
            removals.push(b.remove(&grant, names.then_some(&first))?);
        }
        b.time(
            &format!("300 of one grant over 300 receipted writes, naming the first: {names}"),
            &removals,
        )?;
    }
    Ok(())
}

/// Removals of one grant, none of which names an entry, over writes that a
/// receipt covers. `MYKO_GRID` gives the pairs, as `removals x writes`.
#[test]
#[ignore = "a measurement"]
fn what_removals_cost_beside_many_writes() -> Outcome {
    let grid = std::env::var("MYKO_GRID")
        .unwrap_or_else(|_| "300x300 3000x300 300x3000 3000x3000".to_owned());
    for pair in grid.split_whitespace() {
        let (removals, writes) = pair.split_once('x').ok_or("removals x writes")?;
        let (removals, writes): (u64, u64) = (removals.parse()?, writes.parse()?);
        let mut b = bench()?;
        let (grant, _) = b.grant_with_writes(writes)?;
        for _ in 0..3 {
            let receipt = b.w.mesh.receipt(b.reader, b.w.project)?;
            b.w.mesh.deliver(b.granter, &receipt)?;
        }
        let removals = (0..removals)
            .map(|_| b.remove(&grant, None))
            .collect::<Outcome<Vec<_>>>()?;
        b.time(pair, &removals)?;
        let start = Instant::now();
        b.w.mesh.restart(b.reader)?;
        println!("  opened again in {:?}", start.elapsed());
        let start = Instant::now();
        b.w.mesh.receipt(b.reader, b.w.project)?;
        let first = start.elapsed();
        let start = Instant::now();
        b.w.mesh.receipt(b.reader, b.w.project)?;
        println!("  signed in {first:?}, and again in {:?}", start.elapsed());
    }
    Ok(())
}

/// A receipt that names many removals, signed by a voter and by a stranger.
#[test]
#[ignore = "a measurement"]
fn what_a_receipt_with_many_names_costs() -> Outcome {
    for names in [100_000_u32, 400_000] {
        let mut b = bench()?;
        let grant = b.grant_with_writes(1)?.0;
        let known: Vec<EntryId> = (0..names)
            .map(|number| {
                let hash = blake3::hash(&number.to_be_bytes());
                EntryId::parse(&format!("entry-blake3:{}", hash.to_hex()))
            })
            .collect::<Result<_, _>>()?;
        let stranger = b.w.mesh.start("stranger")?;
        for (by, who) in [(b.granter, "a voter"), (stranger, "a stranger")] {
            let receipt = Receipt::new(
                b.w.owner,
                DecisionId::founding(&b.w.owner),
                b.w.mesh.node(by)?.id(),
                Vec::new(),
                WallTime(0),
            )
            .ok_or("no heads")?
            .naming(known.clone());
            let content = Content::Receipt(receipt);
            let entry = if by == stranger {
                b.w.mesh.forge_content(by, b.w.project, &content)?
            } else {
                let link = Link::after(&head_of(&grant)?).ok_or("the chain is full")?;
                b.w.mesh.forge_at(by, Place::Next(link), &content)?
            };
            let start = Instant::now();
            b.w.mesh.deliver(b.reader, &entry)?;
            let taken = start.elapsed();
            let start = Instant::now();
            b.w.mesh.restart(b.reader)?;
            println!(
                "{names} names by {who}: taken in {taken:?}, opened again in {:?}",
                start.elapsed()
            );
        }
    }
    Ok(())
}
