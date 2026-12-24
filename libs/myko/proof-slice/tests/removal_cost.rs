//! What removals cost a node that holds the work they withdraw. A
//! measurement, run by hand with `--ignored --nocapture` on a release build.

#![allow(clippy::panic_in_result_fn)]

use std::time::Instant;

use myko_entry::{Entry, Removal, Removed, Statement};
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
