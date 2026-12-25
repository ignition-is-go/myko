//! A change of a level carries what a majority of the voters reads. Here is
//! who is asked, when, and what each kind of build makes of it.

#![allow(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::{BTreeMap, VecDeque};

use myko_entry::{
    Act, Authority, Content, Control, DecisionId, Entry, Following, MajorityRefused, Majors,
    Message, Motion, NodeId, Opened, Proof, RecordId, RecordVersion, SignedReads, Strict, Wants,
};
use myko_node::{
    Build, LevelReading, LevelRefused, Outcome as Learned, Refusal, Step, Verdict, WriteError,
};
use myko_proof_slice::{Outcome, UNSEEN, Who, World, note};

const LAMPS: &str = "proof-slice-lamps";

fn majors(to: &[(&str, u32)]) -> Outcome<Majors> {
    let majors: BTreeMap<_, _> = to
        .iter()
        .map(|(package, major)| ((*package).into(), *major))
        .collect();
    Ok(Majors::new(majors).ok_or("a package")?)
}

/// The change that puts the lamps at `to`, before anybody said what it reads.
fn level(to: u32) -> Outcome<Motion> {
    let (ty, subject) = Control::levels();
    Ok(Motion {
        ty,
        subject,
        edit: majors(&[(LAMPS, to)])?.edit().ok_or("an edit")?,
        ready: Vec::new(),
    })
}

fn record(w: &World) -> Outcome<RecordId> {
    Ok(level(1)?.record(w.project))
}

/// Starts `who` again as a build that reads the lamps up to `newest`.
fn runs(w: &mut World, who: Who, newest: u32) -> Outcome {
    w.mesh.install(who, reader(newest))
}

fn reader(newest: u32) -> Build {
    Build::storing()
        .reading(&note().package, 1)
        .reading(LAMPS, newest)
}

/// Every message sent among the voters, by kind.
type Sent = BTreeMap<&'static str, usize>;

const fn kind(message: &Message) -> &'static str {
    match message {
        Message::Prepare { .. } => "prepare",
        Message::Promised { .. } => "promised",
        Message::Propose(_) => "propose",
        Message::Voted { .. } => "voted",
        Message::Outranked { .. } => "outranked",
        Message::Ask { .. } => "ask",
        Message::Stated { .. } => "stated",
        Message::Decisions { .. } => "decisions",
        Message::Behind { .. } => "behind",
        Message::Lacks { .. } => "lacks",
        Message::Entries { .. } => "entries",
        Message::Leads { .. } => "leads",
        Message::Way { .. } => "way",
    }
}

/// Carries every message among `up` that `passes` lets through, as bytes.
/// Answers all that `by` learned.
fn carried(
    w: &mut World,
    by: Who,
    up: &[Who],
    step: Step,
    passes: impl Fn(&NodeId, &Message) -> bool,
) -> Outcome<(Vec<Learned>, Sent)> {
    let mut learned = step.outcomes;
    let mut sent = Sent::new();
    let from = w.mesh.node(by)?.id();
    let mut wire: VecDeque<_> = step
        .send
        .into_iter()
        .map(|(to, message)| (from, to, message))
        .collect();
    while let Some((from, to, message)) = wire.pop_front() {
        *sent.entry(kind(&message)).or_default() += 1;
        for who in up {
            if w.mesh.node(*who)?.id() != to || !passes(&from, &message) {
                continue;
            }
            let message = Message::decode(&message.encode())?;
            let step = w.mesh.node_mut(*who)?.answer(from, message)?;
            if *who == by {
                learned.extend(step.outcomes);
            }
            wire.extend(step.send.into_iter().map(|(next, one)| (to, next, one)));
        }
    }
    Ok((learned, sent))
}

fn decide(w: &mut World, by: Who, to: u32, version: u64) -> Outcome<Step> {
    let wish = level(to)?;
    let project = w.project;
    Ok(w.mesh
        .node_mut(by)?
        .decide(project, wish, RecordVersion(version))?)
}

fn entry_of(learned: &[Learned]) -> Outcome<Entry> {
    learned
        .iter()
        .find_map(|one| match one {
            Learned::Decided { entries, .. } => entries.first().cloned(),
            _ => None,
        })
        .ok_or_else(|| format!("not decided: {learned:?}").into())
}

/// Who says in `entry` that it reads the level, and up to which major.
fn readers(entry: &Entry) -> Outcome<BTreeMap<NodeId, u32>> {
    let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
        return Err("a change".into());
    };
    Ok(change
        .authority
        .ready()
        .iter()
        .map(|stated| (stated.voter, stated.reads.get()[LAMPS]))
        .collect())
}

fn at(w: &World, who: Who) -> Outcome<LevelReading> {
    Ok(w.mesh.node(who)?.level(&w.project, LAMPS))
}

/// Two of three read the level, and it is decided. The third signs it as
/// well, though it cannot read it, and holds the package from then on.
#[test]
fn a_level_is_decided_once_a_majority_reads_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let [a_id, b_id, c_id] = [a, b, c].map(|who| w.mesh.node(who).map(myko_node::Node::id));
    let (a_id, b_id, c_id) = (a_id?, b_id?, c_id?);
    for (who, newest) in [(a, 2), (b, 1), (c, 1)] {
        runs(&mut w, who, newest)?;
    }
    let step = decide(&mut w, a, 2, 1)?;
    let (learned, sent) = carried(&mut w, a, &[a, b, c], step, |_, _| true)?;
    let root = w.project;
    let short = |voter| Learned::NotReady {
        root,
        voter,
        reads: majors(&[(LAMPS, 1)]).ok(),
    };
    assert_eq!(learned.len(), 2);
    assert!(learned.contains(&short(b_id)) && learned.contains(&short(c_id)));
    assert_eq!(sent.get("propose"), None);
    let waiting = w.mesh.node(a)?.waiting()?;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].answered, [a_id]);
    assert_eq!(waiting[0].missing.len(), 2);

    // c is upgraded, further than it needs. Nobody signs before that.
    runs(&mut w, c, 7)?;
    let step = decide(&mut w, a, 2, 1)?;
    let (learned, sent) = carried(&mut w, a, &[a, b, c], step, |_, _| true)?;
    let raised = entry_of(&learned)?;
    assert_eq!(readers(&raised)?, BTreeMap::from([(a_id, 2), (c_id, 7)]));
    assert_eq!(sent.get("voted"), Some(&2), "b signs what it cannot read");
    for who in [b, c] {
        assert_eq!(w.mesh.deliver(who, &raised)?, Verdict::Accepted);
    }
    assert_eq!(at(&w, a)?, LevelReading::At(2));
    assert_eq!(at(&w, b)?, LevelReading::Held { reads: 1, root: 2 });
    assert!(w.mesh.node(b)?.waiting()?.is_empty());
    Ok(())
}

/// Two voters signed a level, and then nobody that reads it is left. A voter
/// that does not read it finishes it with the statements it was made with. It
/// asks nobody what it reads.
#[test]
fn a_half_decided_level_is_finished_by_voters_that_do_not_read_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let a_id = w.mesh.node(a)?.id();
    let step = decide(&mut w, a, 2, 1)?;
    // The votes for it are lost.
    let (learned, sent) = carried(&mut w, a, &[a, b], step, |_, message| {
        !matches!(message, Message::Voted { .. })
    })?;
    assert_eq!((learned.len(), sent.get("voted")), (0, Some(&1)));
    for who in [a, b, c] {
        runs(&mut w, who, 1)?;
    }
    let owner = w.owner;
    let step = w.mesh.node_mut(c)?.finish(owner)?;
    let (learned, sent) = carried(&mut w, c, &[b, c], step, |_, _| true)?;
    assert_eq!(sent.get("ask"), None);
    let raised = entry_of(&learned)?;
    assert!(readers(&raised)?.contains_key(&a_id));
    assert_eq!(w.mesh.deliver(a, &raised)?, Verdict::Accepted);
    for who in [a, c] {
        assert_eq!(at(&w, who)?, LevelReading::Held { reads: 1, root: 2 });
    }
    // A joiner that was never asked checks it from the entry alone.
    let joiner = w.mesh.start_built("joiner", reader(1))?;
    w.join(joiner)?;
    let founder = w.mesh.node(joiner)?.level(&w.project, LAMPS);
    assert_eq!(founder, LevelReading::Unrecorded);
    w.mesh.relay(c, joiner, &raised.header().chain(), None)?;
    assert_eq!(at(&w, joiner)?, LevelReading::Held { reads: 1, root: 2 });
    Ok(())
}

/// A statement holds after the build that made it is gone. So a retry uses
/// it and asks nobody. It serves no later change, and then the voters are
/// asked again, in the round that the proposer holds.
#[test]
fn a_statement_says_what_ran_when_it_was_signed() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let b_id = w.mesh.node(b)?.id();
    runs(&mut w, b, 2)?;
    // b says it reads 2, and its promise is lost. Then b is put back.
    let step = decide(&mut w, a, 2, 1)?;
    let (learned, sent) = carried(&mut w, a, &[a, b], step, |_, message| {
        !matches!(message, Message::Promised { .. })
    })?;
    assert_eq!((learned.len(), sent.get("stated")), (0, Some(&1)));
    runs(&mut w, b, 1)?;
    let step = decide(&mut w, a, 2, 1)?;
    let (learned, sent) = carried(&mut w, a, &[a, b], step, |_, _| true)?;
    assert_eq!(sent.get("ask"), None);
    assert_eq!(readers(&entry_of(&learned)?)?.get(&b_id), Some(&2));

    let step = decide(&mut w, a, 3, 2)?;
    let (learned, sent) = carried(&mut w, a, &[a, b], step, |_, _| true)?;
    assert_eq!(sent, Sent::from([("ask", 2), ("stated", 1)]));
    let says_one = Learned::NotReady {
        root: w.project,
        voter: b_id,
        reads: majors(&[(LAMPS, 1)]).ok(),
    };
    assert_eq!(learned, [says_one]);
    let waiting = w.mesh.node(a)?.waiting()?;
    assert_eq!((waiting.len(), &waiting[0].wanted), (1, &vec![record(&w)?]));
    assert_eq!(waiting[0].answered, [w.mesh.node(a)?.id()]);
    runs(&mut w, b, 3)?;
    let step = decide(&mut w, a, 3, 2)?;
    let (learned, sent) = carried(&mut w, a, &[a, b], step, |_, _| true)?;
    let expected = [
        ("ask", 2),
        ("stated", 1),
        ("propose", 2),
        ("voted", 1),
        ("decisions", 2),
    ];
    assert_eq!(sent, Sent::from(expected));
    assert_eq!(readers(&entry_of(&learned)?)?.get(&b_id), Some(&3));
    Ok(())
}

/// Builds that read 9 decide level 2, and then all are put back to builds that
/// read 2. What they said before level 2 was decided raises nothing after it.
#[test]
fn statements_made_before_a_level_was_decided_raise_no_later_one() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let all = [a, b, c];
    let step = decide(&mut w, a, 2, 1)?;
    let (learned, _) = carried(&mut w, a, &all, step, |_, _| true)?;
    let two = entry_of(&learned)?;
    let Ok(Opened::Content(Content::Change(change))) = two.open() else {
        return Err("a change".into());
    };
    let old = change.authority.ready().to_vec();
    assert!(old.iter().all(|stated| stated.reads.get()[LAMPS] == 9));
    for who in all {
        w.mesh.deliver(who, &two)?;
        runs(&mut w, who, 2)?;
    }
    runs(&mut w, a, 9)?;
    let mut wish = level(9)?;
    wish.ready = old;
    let project = w.project;
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, wish, RecordVersion(2))?;
    let (learned, sent) = carried(&mut w, a, &all, step, |_, _| true)?;
    assert_eq!(sent.get("ask"), Some(&2), "{learned:?}");
    assert_eq!(sent.get("propose"), None, "nobody but a reads 9");
    assert_eq!(at(&w, b)?, LevelReading::At(2));
    Ok(())
}

/// A level is half decided while a node asks for the one after it. Nobody is
/// asked about the second before the first is finished, and then everybody is.
#[test]
fn nobody_speaks_for_a_change_that_follows_an_open_one() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let step = decide(&mut w, a, 2, 1)?;
    let no_votes = |_: &NodeId, message: &Message| !matches!(message, Message::Voted { .. });
    carried(&mut w, a, &[a, b, c], step, no_votes)?;
    let step = decide(&mut w, c, 9, 2)?;
    assert!(step.send.iter().all(|(_, one)| kind(one) == "prepare"));
    // The first is finished in c's round. Then every voter is put back.
    let first_only = |_: &NodeId, message: &Message| kind(message) != "ask";
    let (learned, sent) = carried(&mut w, c, &[a, b, c], step, first_only)?;
    let one = entry_of(&learned)?;
    assert_eq!(sent.get("ask"), Some(&2));
    for who in [a, b] {
        w.mesh.deliver(who, &one)?;
        runs(&mut w, who, 2)?;
    }
    let step = decide(&mut w, c, 9, 2)?;
    let (learned, sent) = carried(&mut w, c, &[a, b, c], step, |_, _| true)?;
    assert_eq!((sent.get("stated"), sent.get("propose")), (Some(&2), None));
    assert_eq!(learned.len(), 2, "{learned:?}");
    Ok(())
}

/// The question names the newest decision that its sender knows. A voter that
/// lacks it asks for it first, and one that knows a newer one hands that over.
/// What it states names the last change of the level, so it holds while others
/// decide something else, and for no later level.
#[test]
fn a_voter_speaks_only_for_the_change_that_is_next() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (a_id, b_id) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let ask = |step: &Step| {
        let mut asks = step.send.iter();
        asks.find(|(to, one)| *to == b_id && kind(one) == "ask")
            .map(|(_, one)| one.clone())
            .ok_or("it asks b")
    };
    let first = decide(&mut w, a, 2, 1)?;
    let old = ask(&first)?;
    let (learned, _) = carried(&mut w, a, &[a, c], first, |_, _| true)?;
    entry_of(&learned)?;
    let newest = w.mesh.node(a)?.newest_decision(w.owner)?.0;
    let step = decide(&mut w, a, 3, 2)?;
    let next = ask(&step)?;
    // b does not know version 1, and asks for it. Shown it, it answers.
    let step = w.mesh.node_mut(b)?.answer(a_id, next.clone())?;
    let [(_, behind @ Message::Behind { .. })] = step.send.as_slice() else {
        return Err(format!("it is behind: {step:?}").into());
    };
    let brought = w.mesh.node_mut(a)?.answer(b_id, behind.clone())?;
    let decisions = brought.send.into_iter().find_map(|(_, one)| match one {
        Message::Decisions { .. } => Some(one),
        _ => None,
    });
    let _ = w
        .mesh
        .node_mut(b)?
        .answer(a_id, decisions.ok_or("a has it")?)?;
    let step = w.mesh.node_mut(b)?.answer(a_id, next)?;
    let [(_, Message::Stated { said, .. })] = step.send.as_slice() else {
        return Err(format!("it answers: {step:?}").into());
    };
    let [(_, stated)] = said.reads.as_slice() else {
        return Err("it states one level".into());
    };
    let nodes = w.mesh.node(b)?.designated(&w.owner)?.ok_or("a list")?;
    for last in [DecisionId::founding(&w.owner), newest] {
        let following = Following {
            owner: w.owner,
            root: w.project,
            last,
        };
        assert_eq!(stated.is_signed(&following, &nodes), last == newest);
    }
    // The question about version 1 comes late.
    let step = w.mesh.node_mut(b)?.answer(a_id, old)?;
    let [(_, Message::Decisions { above, .. })] = step.send.as_slice() else {
        return Err(format!("it hands over the newest: {step:?}").into());
    };
    assert_eq!(above.last().map(|one| one.decision.id()), Some(newest));
    Ok(())
}

/// The statements may come before the promises or after them, in a round that
/// was given up as well.
#[test]
fn a_statement_counts_whenever_it_comes() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (a_id, b_id) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let step = decide(&mut w, a, 2, 1)?;
    let late = step
        .send
        .into_iter()
        .find(|(to, message)| *to == b_id && kind(message) == "ask")
        .ok_or("it asks b")?
        .1;
    let step = decide(&mut w, a, 2, 1)?;
    let no_reads = |_: &NodeId, message: &Message| kind(message) != "ask";
    let (learned, _) = carried(&mut w, a, &[a, b, c], step, no_reads)?;
    assert_eq!(learned, []);
    let said = w.mesh.node_mut(b)?.answer(a_id, late)?.send;
    let step = w.mesh.node_mut(a)?.answer(b_id, said[0].1.clone())?;
    let (learned, _) = carried(&mut w, a, &[a, b, c], step, |_, _| true)?;
    entry_of(&learned)?;
    // It comes again, and changes nothing.
    let step = w.mesh.node_mut(a)?.answer(b_id, said[0].1.clone())?;
    assert!(step.send.is_empty() && step.outcomes.is_empty());
    Ok(())
}

/// A caller may hand in the statements it has. The node takes them when they
/// hold, and asks when they do not.
#[test]
fn a_caller_may_bring_the_statements() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let sign = |w: &World, who: Who, to| -> Outcome<SignedReads> {
        let reads = majors(&[(LAMPS, to)])?;
        let id = w.mesh.node(who)?.id();
        let first = Following {
            owner: w.owner,
            root: project,
            last: DecisionId::founding(&w.owner),
        };
        Ok(SignedReads::sign(
            &first,
            id,
            reads,
            UNSEEN,
            &w.mesh.key(who)?,
        ))
    };
    for (short, asks) in [(1, Some(&2)), (2, None)] {
        let mut wish = level(2)?;
        wish.ready = vec![sign(&w, b, 2)?, sign(&w, c, short)?];
        wish.ready.sort_by_key(|stated| stated.voter);
        let step = w
            .mesh
            .node_mut(a)?
            .decide(project, wish, RecordVersion(1))?;
        let (_, sent) = carried(&mut w, a, &[], step, |_, _| true)?;
        assert_eq!(sent.get("ask"), asks, "{short}");
    }
    Ok(())
}

/// The only voter says what it reads in the entry itself, and asks nobody. It
/// does not decide a level that it does not read.
#[test]
fn a_sole_voter_says_it_for_itself() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let a_id = w.mesh.node(a)?.id();
    runs(&mut w, a, 2)?;
    let step = decide(&mut w, a, 2, 1)?;
    assert!(step.send.is_empty());
    let raised = entry_of(&step.outcomes)?;
    assert_eq!(readers(&raised)?, BTreeMap::from([(a_id, 2)]));
    let project = w.project;
    let above = w
        .mesh
        .node_mut(a)?
        .decide(project, level(3)?, RecordVersion(2));
    assert!(matches!(
        above,
        Err(WriteError::Level(LevelRefused::NeedsNewer { .. }))
    ));
    let levels = record(&w)?;
    assert_eq!(
        w.mesh.node_mut(a)?.last_change(&levels)?.version,
        RecordVersion(1)
    );
    Ok(())
}

/// A voter says what it reads to the other voters, and to nobody else. A
/// package it does not know it leaves out.
#[test]
fn only_a_voter_is_told_what_another_reads() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let outsider = w.mesh.start("outsider")?;
    w.join(outsider)?;
    let [a_id, b_id, stranger] =
        [a, b, outsider].map(|who| w.mesh.node(who).map(myko_node::Node::id));
    let (a_id, b_id, stranger) = (a_id?, b_id?, stranger?);
    let step = decide(&mut w, a, 2, 1)?;
    let ask = step
        .send
        .into_iter()
        .map(|(_, message)| message)
        .find(|message| kind(message) == "ask")
        .ok_or("it asks")?;
    let Message::Ask {
        owner,
        finished,
        wants,
    } = ask.clone()
    else {
        return Err("it asks".into());
    };
    let root = w.project;
    assert_eq!(wants.reads, BTreeMap::from([(root, vec![LAMPS.into()])]));
    assert!(wants.receipts.is_none() && wants.accepts.is_none());
    let step = w.mesh.node_mut(b)?.answer(stranger, ask)?;
    assert!(step.send.is_empty() && step.outcomes.is_empty());
    let with = |packages: &[&str]| Message::Ask {
        owner,
        finished,
        wants: Wants {
            reads: [(root, packages.iter().map(|one| (*one).into()).collect())].into(),
            ..Wants::default()
        },
    };
    for (packages, expected) in [
        (&["a package nobody has"][..], None),
        (
            &["a package nobody has", LAMPS],
            Some(majors(&[(LAMPS, 9)])?),
        ),
    ] {
        let step = w.mesh.node_mut(b)?.answer(a_id, with(packages))?;
        let [(to, Message::Stated { said, .. })] = step.send.as_slice() else {
            return Err("it answers".into());
        };
        assert_eq!(*to, a_id);
        let stated = said.reads.first().map(|(_, one)| one);
        assert_eq!(stated.map(|one| one.reads.clone()), expected);
        assert!(stated.is_none_or(|one| one.voter == b_id));
    }
    // One that knows none of them is not a reader, and its name is told.
    let none = Message::Stated {
        owner,
        finished,
        admission: w.mesh.node(b)?.admission(),
        said: myko_entry::Said::default(),
    };
    let step = w.mesh.node_mut(a)?.answer(b_id, none)?;
    assert_eq!(
        step.outcomes,
        [Learned::NotReady {
            root,
            voter: b_id,
            reads: None
        }]
    );
    Ok(())
}

/// The change that puts the lamps at 2 with the statements `ready`, which
/// every voter in `voters` voted for.
fn voted(w: &World, ready: &[SignedReads], voters: &[Who]) -> Outcome<Authority> {
    let first = *voters.first().ok_or("nobody votes")?;
    let raises = BTreeMap::from([(LAMPS.into(), 2)]);
    let (draft, record) = w.mesh.node(first)?.draft_levels(w.project, &raises)?;
    let mut leaf = w.mesh.leaf(first, w.owner, w.project, &draft, record)?;
    let Act::Change(change) = &mut leaf.act else {
        return Err("a change".into());
    };
    change.motion.ready = ready.iter().map(|stated| stated.clone().sealed()).collect();
    let (last, version) = (change.last, change.version);
    let decision = w.mesh.next_decision(first, w.owner, vec![leaf])?;
    let founding = DecisionId::founding(&w.owner);
    let proof: Proof = w.mesh.proof(first, &decision, founding, voters)?;
    let (leaf, backing) = decision.shown(&proof).pop().ok_or("one change")?;
    let Act::Change(change) = leaf.act else {
        return Err("a change".into());
    };
    Ok(Authority::Level {
        decision: Box::new(Strict {
            last_in_root: leaf.last_in_root,
            last,
            version,
            backing,
        }),
        ready: change.motion.ready,
    })
}

/// Every voter voted for a level, and it carries too few statements, or one
/// that does not hold. No node takes it, whatever it reads itself.
#[test]
fn a_level_without_its_statements_is_refused_by_everybody() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let voters = [a, b, c];
    let (project, owner) = (w.project, w.owner);
    let raises = BTreeMap::from([(LAMPS.into(), 2)]);
    let (draft, _) = w.mesh.node(a)?.draft_levels(project, &raises)?;
    let own = |to: u32, name: Who, key: Who| -> Outcome<SignedReads> {
        let reads = majors(&[(LAMPS, to)])?;
        let id = w.mesh.node(name)?.id();
        let following = Following {
            owner,
            root: project,
            last: DecisionId::founding(&owner),
        };
        Ok(SignedReads::sign(
            &following,
            id,
            reads,
            UNSEEN,
            &w.mesh.key(key)?,
        ))
    };
    let id = |who| w.mesh.node(who).map(myko_node::Node::id);
    let minority = |signed| MajorityRefused::Minority { signed, voters: 3 };
    let bad = [
        (vec![], minority(0)),
        (vec![own(2, a, a)?], minority(1)),
        (
            vec![own(2, a, a)?, own(1, b, b)?],
            MajorityRefused::DoesNotRead(id(b)?),
        ),
        (
            vec![own(2, a, a)?, own(2, b, a)?],
            MajorityRefused::BadSignature(id(b)?),
        ),
    ];
    let mut forged = Vec::new();
    for (mut ready, why) in bad {
        ready.sort_by_key(|stated| stated.voter);
        let mut draft = draft.clone();
        draft.authority = voted(&w, &ready, &voters)?;
        forged.push((w.mesh.forge(a, owner, project, draft)?, why));
    }
    let mut ready = vec![own(2, a, a)?, own(7, b, b)?];
    ready.sort_by_key(|stated| stated.voter);
    let whole = voted(&w, &ready, &voters)?;
    let Authority::Level { decision, .. } = whole.clone() else {
        return Err("a level".into());
    };
    let mut without = draft.clone();
    without.authority = Authority::Strict(decision);
    let without = w.mesh.forge(a, owner, project, without)?;
    runs(&mut w, c, 1)?;
    for who in [b, c] {
        for (entry, why) in &forged {
            assert_eq!(
                w.mesh.deliver(who, entry)?,
                Verdict::Refused(Refusal::NotReady(*why))
            );
        }
        assert!(matches!(
            w.mesh.deliver(who, &without)?,
            Verdict::Refused(Refusal::Malformed(_))
        ));
        assert_eq!(at(&w, who)?, LevelReading::Unrecorded);
    }
    // With its statements the same decision stands.
    let mut good = draft;
    good.authority = whole;
    let good = w.mesh.forge(b, owner, project, good)?;
    assert_eq!(w.mesh.deliver(c, &good)?, Verdict::Accepted);
    assert_eq!(at(&w, c)?, LevelReading::Held { reads: 1, root: 2 });
    Ok(())
}
