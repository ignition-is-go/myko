//! Nodes that learn a history of sign-ins by walks alone.
//!
//! One node of the owner starts with an empty disk and copies the owner's roots
//! from two others: one that holds the whole history, and one that holds some
//! of it as headers. The walks are cut, the node starts again between them, and
//! the roots come in any order. At the end it has to judge every entry as the
//! plain function judges the whole set.
//!
//! A guest may read one thing of the owner's and not the root where the
//! sign-ins are proved. It must not take or refuse what was written in one, and
//! must say what it lacks.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Access, ChainId, Content, Delivery, Durable, EntryId, Grant, Holder, Opened, Part, Place,
    Removed, Root, Scope, Signer, Statement,
};
use myko_journal::{Journal, MemoryJournal};
use myko_node::{Awaiting, Gap, Node, Standing, Verdict};
use myko_proof_slice::{
    Mesh, Outcome, Who,
    plain::{Plain, plain_with},
};

use super::{Dice, History, Tally, against_plain, disk};

const ROOMS: [usize; 4] = [1, 400, 3_000, 200_000];
/// The owner's own root and the two things of the owner.
const OWNED: usize = 3;

/// Goes on with a walk to its end, or stops after `most` replies.
fn walk(mesh: &mut Mesh, (from, to): (Who, Who), root: Root, space: usize, most: usize) -> Outcome {
    let source = mesh.node(from)?.key();
    let mut walk = mesh.node(to)?.walk(root, source)?;
    for _ in 0..most {
        if mesh.step(&mut walk, from, to, space, |_| ())?.is_none() {
            break;
        }
    }
    Ok(())
}

/// One walk of one of `roots`, which may be cut.
fn walk_a_part(mesh: &mut Mesh, dice: &mut Dice, way: (Who, Who), roots: &[Root]) -> Outcome {
    let (root, space) = (dice.pick(roots)?, dice.pick(&ROOMS)?);
    let most = dice.pick(&[1, 3, 10, usize::MAX])?;
    walk(mesh, way, root, space, most)
}

/// Walks `roots` from `from` until a round brings nothing.
fn walk_all(mesh: &mut Mesh, (from, to): (Who, Who), roots: &[Root]) -> Outcome {
    for _ in 0..12 {
        let before = disk(mesh, to)?;
        for root in roots {
            walk(mesh, (from, to), *root, 3_000, usize::MAX)?;
        }
        if before == disk(mesh, to)? {
            return Ok(());
        }
    }
    Err("walks that bring something for ever".into())
}

/// What a copy of `roots` can hold of `set`: the entries there, and the
/// founding of every principal. Also which entries are of the roots.
fn copied(set: &[Durable], roots: &[Root]) -> (Vec<Durable>, BTreeSet<EntryId>) {
    let chains: BTreeSet<ChainId> = set
        .iter()
        .filter_map(|one| one.header().opening())
        .filter(|(_, root)| roots.contains(root))
        .map(|(key, root)| ChainId::of(&key, &root))
        .collect();
    let mut of_the_roots = BTreeSet::new();
    let copied = set
        .iter()
        .filter(|one| {
            let header = one.header();
            let is_of_them = chains.contains(&header.chain());
            if is_of_them {
                of_the_roots.insert(header.id());
            }
            is_of_them || matches!(header.founds(), Some(Root::Principal(_)))
        })
        .cloned()
        .collect();
    (copied, of_the_roots)
}

/// The roots of which `set` holds the founding, and the others. Nobody knows the
/// owner of a root whose founding reached no node, so no source gives what lies
/// there. A fork of a key under it stays unseen.
fn by_founding(set: &[Durable], roots: &[Root]) -> (Vec<Root>, Vec<Root>) {
    let founded: BTreeSet<Root> = set.iter().filter_map(|one| one.header().founds()).collect();
    roots.iter().partition(|root| founded.contains(root))
}

fn gaps_of(mesh: &Mesh, who: Who, roots: &[Root]) -> Outcome<BTreeMap<Root, Vec<Gap>>> {
    let gaps_in = |root: &Root| Ok((*root, mesh.node(who)?.gaps(root, &Part::All)?));
    roots.iter().map(gaps_in).collect()
}

/// The roots that no source gives and that the walker does not name as a gap.
fn unwalked(lost: &[Root], gaps: &BTreeMap<Root, Vec<Gap>>) -> Vec<String> {
    let is_named = |root: &Root| {
        let gaps = gaps.get(root);
        gaps.is_some_and(|gaps| gaps.contains(&Gap::NeverWalked))
    };
    let silent = lost.iter().filter(|root| !is_named(root));
    silent
        .map(|root| format!("walked: {root} has no founding, and {gaps:?}"))
        .collect()
}

/// The offers to lend, and what takes each back, by its own signer in the same
/// chain.
fn offers(history: &History) -> (BTreeSet<EntryId>, BTreeMap<EntryId, EntryId>) {
    let offers: BTreeSet<EntryId> = history
        .made
        .iter()
        .filter(|made| made.name.contains(": lending"))
        .map(|made| made.entry.header().id())
        .collect();
    let mut withdrawn = BTreeMap::new();
    for made in &history.made {
        // What was filled in badly does not open.
        if let Ok(Opened::Content(Content::Statement(statement))) = made.entry.open()
            && let Statement::Removal(removal) = *statement
        {
            let Removed::Statement(removed) = removal.removes;
            if offers.contains(&removed) {
                withdrawn.insert(made.entry.header().id(), removed);
            }
        }
    }
    (offers, withdrawn)
}

/// The entries that another one says it comes after or removes, and that lie
/// under another root than that one. Each counts as one that is not held.
fn across(set: &[Durable]) -> BTreeSet<EntryId> {
    let roots: BTreeMap<ChainId, Root> = set
        .iter()
        .filter_map(|one| one.header().opening())
        .map(|(key, root)| (ChainId::of(&key, &root), root))
        .collect();
    let root_of = |one: &Durable| roots.get(&one.header().chain()).copied();
    let under: BTreeMap<EntryId, Root> = set
        .iter()
        .filter_map(|one| Some((one.header().id(), root_of(one)?)))
        .collect();
    let mut across = BTreeSet::new();
    for one in set {
        let Some(root) = root_of(one) else {
            continue;
        };
        let before = match &one.header().fields().place {
            Place::Next(link) => Some(link.previous()),
            Place::First { .. } | Place::Transient { .. } => None,
        };
        let named = before.into_iter().chain(removed_by(one));
        across.extend(named.filter(|id| under.get(id).is_some_and(|other| *other != root)));
    }
    across
}

/// What `one` removes, when it is a removal and held whole.
fn removed_by(one: &Durable) -> Option<EntryId> {
    let Delivery::Full(entry) = one.delivery() else {
        return None;
    };
    let statement = match entry.open() {
        Ok(Opened::Content(Content::Statement(statement))) => *statement,
        Ok(Opened::Content(Content::Through(through))) => through.statement,
        _ => return None,
    };
    match statement {
        Statement::Removal(removal) => {
            let Removed::Statement(id) = removal.removes;
            Some(id)
        }
        _ => None,
    }
}

/// The offers that an acceptance in `set` takes up. By then something names
/// the lender, so a walker is given the offer or says that it lacks it.
fn taken_up(set: &[Durable], plainly: &BTreeMap<EntryId, Plain>) -> BTreeSet<EntryId> {
    let stands = |id: &EntryId| {
        let plain = plainly.get(id);
        plain.is_some_and(|plain| matches!(plain, Plain::ForNow | Plain::Covered | Plain::Final))
    };
    set.iter()
        .filter(|one| stands(&one.header().id()))
        .filter_map(|one| match one.delivery() {
            Delivery::Full(entry) => match entry.open() {
                Ok(Opened::Content(Content::Statement(statement))) => match *statement {
                    Statement::LendingAccepted(accepted) => Some(accepted.lending),
                    _ => None,
                },
                _ => None,
            },
            Delivery::Withheld(_) => None,
        })
        .collect()
}

/// Whether both nodes say that an entry waits for one sign-in, which `whole`
/// cannot judge either, and the walker names it. The chain of an owner's node
/// has a hole there, so no walk gives the sign-in.
fn is_beyond(
    whole: &Standing,
    walker: &Standing,
    sign_in: impl Fn(&EntryId) -> Outcome<Option<Standing>>,
    gaps: &BTreeMap<Root, Vec<Gap>>,
) -> Outcome<bool> {
    Ok(match walker.verdict {
        Verdict::Pending(Awaiting::Statement(on)) if whole.verdict == walker.verdict => {
            sign_in(&on)?.is_some_and(|sign_in| !sign_in.in_chain)
                && gaps.values().flatten().any(|gap| *gap == Gap::SignIn(on))
        }
        _ => false,
    })
}

/// Gives each source the disk of a receiver, and the walker an empty one.
fn begin(mesh: &mut Mesh, sources: [(Who, Who); 2], walker: Who, roots: &[Root]) -> Outcome {
    for (who, from) in sources {
        let held = mesh.snapshot(from)?;
        mesh.roll_back(who, held)?;
    }
    mesh.roll_back(walker, MemoryJournal::new())?;
    for root in roots {
        mesh.node_mut(walker)?.want(*root, [Part::All])?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub fn by_walks(history: &mut History, dice: &mut Dice, tally: &mut Tally) -> Outcome<Vec<String>> {
    let [whole, some, walker] = *history.cast.get(..3).ok_or("the owner's nodes")? else {
        return Err("three nodes of the owner".into());
    };
    let [one, _, _, partial, _] = *history.receivers.as_slice() else {
        return Err("five receivers".into());
    };
    let guest = guest(history, dice, one)?;
    let roots: Vec<Root> = history.roots.iter().copied().take(OWNED).collect();
    let sessions: Vec<EntryId> = history.sessions.iter().map(|(id, ..)| *id).collect();
    let providers = history.providers.clone();
    let (offers, withdrawn) = offers(history);
    let mesh = &mut history.w.mesh;
    begin(mesh, [(whole, one), (some, partial)], walker, &roots)?;
    let mut failures = Vec::new();
    for _ in 0..dice.below(8) {
        let from = dice.pick(&[whole, some])?;
        walk_a_part(mesh, dice, (from, walker), &roots)?;
        if dice.chance(20) {
            mesh.restart(walker)?;
        }
        if dice.chance(30) {
            failures.extend(against_plain(mesh, walker, &providers, &sessions)?);
        }
        tally.count("walked: a walk that may be cut");
    }
    let mut order = roots.clone();
    dice.shuffle(&mut order);
    walk_all(mesh, (whole, walker), &order)?;
    failures.extend(against_plain(mesh, walker, &providers, &sessions)?);

    let all = disk(mesh, whole)?;
    let (set, of_the_roots) = copied(&all, &roots);
    let plainly = plain_with(&set, mesh.now(), &providers);
    let everything = plain_with(&all, mesh.now(), &providers);
    let across = across(&all);
    let taken_up = taken_up(&set, &plainly);
    let (served, lost) = by_founding(&all, &roots);
    let as_given = plain_with(&copied(&all, &served).0, mesh.now(), &providers);
    let gaps = gaps_of(mesh, walker, &roots)?;
    failures.extend(unwalked(&lost, &gaps));
    for (id, plain) in plainly.iter().filter(|(id, _)| of_the_roots.contains(id)) {
        let said = mesh.node(walker)?.standing_of(id)?;
        // A removal that waits can name an entry of a stranger. No source gives
        // that one, so the walker cannot tell that it is nothing to this entry.
        // It accepts the same, is less sure, and says which entry it lacks.
        let is_of_a_stranger = |lacks: EntryId| -> Outcome<bool> {
            let standing = mesh.node(whole)?.standing_of(&lacks)?;
            let is_nothing = standing.is_none_or(|it| !it.in_chain);
            Ok(is_nothing && mesh.node(walker)?.standing_of(&lacks)?.is_none())
        };
        // The other way round, the source may hold an entry that waits for one
        // that nobody has, or that it names across roots, which counts as the
        // same. It is in no chain, so no walk gives it.
        let of_the_source = mesh.node(whole)?.standing_of(id)?;
        let waits_for = of_the_source.as_ref().and_then(|standing| standing.lacks);
        let is_nowhere = |lacks: EntryId| -> Outcome<bool> {
            Ok(across.contains(&lacks) || mesh.node(whole)?.standing_of(&lacks)?.is_none())
        };
        let is_surer = waits_for.map(is_nowhere).transpose()? == Some(true);
        let lacks = said.as_ref().and_then(|said| said.lacks);
        let is_unsure = lacks.map(is_of_a_stranger).transpose()? == Some(true);
        let is_beyond_the_source = match (&of_the_source, &said) {
            (Some(theirs), Some(ours)) => {
                let sign_in = |on: &EntryId| Ok(mesh.node(whole)?.standing_of(on)?);
                is_beyond(theirs, ours, sign_in, &gaps)?
            }
            _ => false,
        };
        let takes_back_an_unseen_offer = match withdrawn.get(id) {
            Some(offer) => mesh.node(walker)?.standing_of(offer)?.is_none(),
            None => false,
        };
        if taken_up.contains(id) {
            tally.count("walked: an offer that the owner took up");
        }
        match said.as_ref().map(Plain::of) {
            Some(said) if said == *plain => tally.count("walked: judged as by one that saw all"),
            Some(Plain::Covered | Plain::ForNow) if *plain == Plain::Final && is_unsure => {
                tally.count("walked: less sure for an entry of a stranger");
            }
            Some(Plain::Final) if matches!(plain, Plain::Covered | Plain::ForNow) && is_surer => {
                tally.count("walked: surer, without what waits for an entry that is not there");
            }
            // Nothing names a lender before its offer is accepted.
            None if offers.contains(id) && !taken_up.contains(id) => {
                tally.count("walked: an offer that nobody took up");
            }
            None if takes_back_an_unseen_offer => {
                tally.count("walked: the end of an offer that nobody took up");
            }
            Some(Plain::Waiting) if *plain == Plain::Refused && is_beyond_the_source => {
                tally.count("walked: waits for a sign-in that its source cannot judge");
            }
            // Nobody asks a source for what proves nothing.
            None if matches!(plain, Plain::Waiting) => tally.count("walked: not given"),
            Some(said) if as_given.get(id) == Some(&said) => {
                tally.count("walked: what lies under a root without a founding decides");
            }
            _ => failures.push(format!(
                "walked: {id} is plainly {plain:?}, and {said:?} by walks, and {of_the_source:?} at the source; {gaps:?}"
            )),
        }
        if everything.get(id) != Some(plain) {
            tally.count("walked: a root that is not copied decides");
        }
    }
    if let Some(guest) = guest {
        failures.extend(asked_by_a_guest(
            history,
            (whole, guest),
            &everything,
            tally,
        )?);
    }
    Ok(failures)
}

/// A node with a grant to read the first thing. None when the entry that says
/// so would not count, since the chain of its signer forked.
fn guest(history: &mut History, dice: &mut Dice, one: Who) -> Outcome<Option<Who>> {
    let who = history.w.mesh.start("guest")?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(history.w.mesh.node(who)?.id()),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let by = dice.below(2);
    let id = history.state(dice, (by, 1), "a grant to a guest", grant)?;
    let made = history.made.last().ok_or("the grant")?.entry.clone();
    history.w.mesh.deliver(one, &made)?;
    let standing = history.w.mesh.node(one)?.standing_of(&id)?;
    let counts = standing.is_some_and(|standing| standing.verdict == Verdict::Accepted);
    Ok(counts.then_some(who))
}

fn asked_by_a_guest(
    history: &mut History,
    (whole, guest): (Who, Who),
    everything: &BTreeMap<EntryId, Plain>,
    tally: &mut Tally,
) -> Outcome<Vec<String>> {
    let project = history.root(1)?;
    let home = history.root(0)?;
    let wrote: BTreeSet<EntryId> = history.wrote.iter().map(|one| one.entry).collect();
    let mesh = &mut history.w.mesh;
    for root in [project, home] {
        mesh.node_mut(guest)?.want(root, [Part::All])?;
    }
    walk_all(mesh, (whole, guest), &[project, home])?;
    let mut failures = Vec::new();
    let node = mesh.node(guest)?;
    let gaps = node.gaps(&project, &Part::All)?;
    let left_out = node.list(project, &Part::All)?.left_out;
    for id in wrote {
        let Some(said) = node.standing_of(&id)? else {
            continue;
        };
        let is_refused = everything.get(&id) == Some(&Plain::Refused);
        match said.verdict {
            Verdict::Pending(Awaiting::Statement(on)) => {
                tally.count("walked: a guest waits for the proof of a sign-in");
                // By all that it holds the signer has no right there, and only
                // the sign-in could say otherwise. That is no gap, and the
                // answer names the chain.
                let chain = record_chain(node, &id)?;
                let stands = matches!(
                    everything.get(&id),
                    Some(Plain::Final | Plain::Covered | Plain::ForNow)
                );
                if left_out.contains(&chain) && !stands {
                    tally.count("walked: a guest leaves out a signer without a right");
                } else if !gaps.contains(&Gap::SignIn(on)) {
                    failures.push(format!(
                        "a guest does not say that {id} lacks {on}: {gaps:?}"
                    ));
                }
            }
            // A read right covers no control type, and what waits may stand
            // behind such a header.
            Verdict::Withheld | Verdict::Pending(_) if !gaps.is_empty() => {
                tally.count("walked: a guest waits for something else");
            }
            // It says that of the header alone, and says too that it lacks it.
            Verdict::Forked(_) | Verdict::Held if !gaps.is_empty() && !is_whole(node, &id)? => {
                tally.count("walked: a guest holds back a header past a fork");
            }
            Verdict::Refused(_) if is_refused => tally.count("walked: refused by a guest too"),
            _ => failures.push(format!("a guest judged {id}: {said:?}")),
        }
    }
    Ok(failures)
}

fn record_chain<J: Journal, S: Signer>(node: &Node<J, S>, id: &EntryId) -> Outcome<ChainId> {
    let record = node.journal().entry(id)?.ok_or("the write of a guest")?;
    Ok(record.durable().header().chain())
}

fn is_whole<J: Journal, S: Signer>(node: &Node<J, S>, id: &EntryId) -> Outcome<bool> {
    let record = node.journal().entry(id)?;
    Ok(record.is_some_and(|record| matches!(record.delivery(), Delivery::Full(_))))
}
