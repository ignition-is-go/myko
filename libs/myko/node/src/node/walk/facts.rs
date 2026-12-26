//! What a node knows of the headers it holds.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ChainHead, ChainId, EntityRef, EntryId, Part, Placing, Root, Scope, Sequence, Signer, Spots,
    Subject, Told,
};
use myko_journal::Journal;

use super::{Node, change_of};
use crate::standing::{Kept, engine::Engine};

/// Which entity each header changes.
#[derive(Debug, Default)]
pub struct Labels {
    /// The headers of which that is known.
    known: Spots,
    /// Those that change an entity, by the entity. A run here holds nothing
    /// that another entity's change lies between.
    of: BTreeMap<EntityRef, Spots>,
    /// The same by chain, as the start of a run, its end and what it does.
    at: BTreeMap<ChainId, BTreeMap<Sequence, (Sequence, Arc<Placing>)>>,
    /// The same for the entries past a fork.
    past: BTreeMap<EntryId, Arc<Placing>>,
    /// The keys of the notes that hold this.
    pub(super) notes: BTreeSet<Vec<u8>>,
    /// What the notes say, until it is taken in.
    pub(super) unread: Vec<(Option<Placing>, Spots)>,
}

/// Which entity a header changes and where it places it. `None` for one that
/// changes no entity.
pub struct Label<T>(pub Option<T>);

impl Labels {
    fn knows(&self, kept: &Kept, fork: Option<Sequence>) -> bool {
        if fork.is_none_or(|fork| kept.number < fork) {
            self.known.run_end(&kept.chain, kept.number).is_some()
        } else {
            self.known.has_id(&kept.id)
        }
    }

    /// Whether something was said of all of these entries, below a fork.
    pub fn has_run(&self, chain: &ChainId, from: Sequence, to: Sequence) -> bool {
        self.known.run_end(chain, from) >= Some(to)
    }

    /// What the header does. `None` when nobody said.
    pub fn label(&self, kept: &Kept, fork: Option<Sequence>) -> Option<Label<&Placing>> {
        if !self.knows(kept, fork) {
            return None;
        }
        if fork.is_some_and(|fork| kept.number >= fork) {
            return Some(Label(self.past.get(&kept.id).map(|placing| &**placing)));
        }
        let run = self
            .at
            .get(&kept.chain)
            .and_then(|runs| runs.range(..=kept.number).next_back());
        Some(Label(run.and_then(|(_, (end, placing))| {
            (*end >= kept.number).then_some(&**placing)
        })))
    }

    /// Takes in what is said of these entries. The runs of one that changes
    /// an entity must hold such headers alone, none of them known before.
    pub fn take(
        &mut self,
        what: Option<&Placing>,
        at: &Spots,
        joins: impl Fn(&ChainId, Sequence, Sequence) -> bool,
    ) {
        let placing = what.cloned().map(Arc::new);
        for (chain, from, to) in at.runs() {
            self.known
                .add_run(chain, from, to, |end, start| joins(&chain, end, start));
            if let Some(placing) = &placing {
                self.of.entry(placing.entity.clone()).or_default().add_run(
                    chain,
                    from,
                    to,
                    |_, _| false,
                );
                self.at
                    .entry(chain)
                    .or_default()
                    .insert(from, (to, Arc::clone(placing)));
            }
        }
        for id in at.ids() {
            self.known.add_id(*id);
            if let Some(placing) = &placing {
                self.of
                    .entry(placing.entity.clone())
                    .or_default()
                    .add_id(*id);
                self.past.insert(*id, Arc::clone(placing));
            }
        }
    }
}

/// What explains the headers for one part of a root.
pub struct Facts<'a> {
    /// The entries that are outside the part, as they were noted for it or
    /// for a part around it.
    outside: Vec<&'a Spots>,
    /// The entities the part is about, when it is about some alone. What a
    /// header changes tells then whether it is of the part.
    pub entities: Option<Arc<BTreeSet<EntityRef>>>,
    pub labels: Option<&'a Labels>,
    /// Whether the node knows the part from the founding of the root on.
    pub walked: bool,
}

impl Facts<'_> {
    /// The entries that hide nothing, save those that a label says change
    /// one of the entities.
    pub fn spots(&self) -> Vec<&Spots> {
        let labeled = self.labels.map(|labels| &labels.known);
        self.outside.iter().copied().chain(labeled).collect()
    }

    /// Whether the header `kept` is known to be outside the part.
    pub fn is_outside(&self, kept: &Kept, fork: Option<Sequence>) -> bool {
        let is_noted = self.outside.iter().any(|spots| {
            if fork.is_none_or(|fork| kept.number < fork) {
                spots.run_end(&kept.chain, kept.number).is_some()
            } else {
                spots.has_id(&kept.id)
            }
        });
        is_noted
            || self
                .labels
                .and_then(|labels| labels.label(kept, fork))
                .is_some_and(|label| {
                    label.0.is_none_or(|placing| {
                        self.entities
                            .as_ref()
                            .is_some_and(|entities| !entities.contains(&placing.entity))
                    })
                })
    }
}

/// As [`Node::joins`].
pub(super) fn joins(
    engine: &Engine,
    root: &Root,
    chain: &ChainId,
    end: Sequence,
    start: Sequence,
) -> bool {
    engine.opening(chain).is_some_and(|(_, of)| of == *root)
        && engine.last(chain).map(|head| head.number) >= start.previous()
        && engine
            .withheld(chain, Some(end))
            .next()
            .is_none_or(|(number, _)| number >= start)
}

/// Whether what changes no entity is outside `part`.
const fn is_of_entities(part: &Part) -> bool {
    matches!(
        part,
        Part::Under(_)
            | Part::These(_)
            | Part::Of(Scope::Subject {
                subject: Subject::Entity(_),
                ..
            })
    )
}

/// The last number up to which `told` says that all is outside `part`.
pub(super) fn told_upto(told: &Told, part: &Part) -> Option<Sequence> {
    let around = told.outside.iter().filter(|(held, _)| part.is_within(held));
    let no_entity = told.no_entity.filter(|_| is_of_entities(part));
    around.map(|(_, upto)| *upto).chain(no_entity).max()
}

/// What `told` comes to by what is said now: these numbers are outside a part,
/// and those change no entity. Only what goes on from the numbers known before
/// counts, so there is one number for each part whatever a source says.
pub(super) fn tell(told: &mut Told, parts: &[Part], outside: &BTreeMap<Part, Spots>, none: &Spots) {
    let chain = told.head.chain;
    let further = |mut upto: Option<Sequence>, spots: &[&Spots]| {
        while let Some(next) = upto.map_or(Some(Sequence::FIRST), Sequence::next)
            && let Some(end) = spots
                .iter()
                .filter_map(|spots| spots.run_end(&chain, next))
                .max()
        {
            upto = Some(end);
        }
        upto
    };
    told.no_entity = further(told.no_entity, &[none]);
    for part in parts {
        let before = told_upto(told, part);
        let mut spots: Vec<_> = outside.get(part).into_iter().collect();
        spots.extend(is_of_entities(part).then_some(none));
        let after = further(before, &spots);
        if let Some(upto) = after.filter(|_| after > before) {
            told.outside.insert(part.clone(), upto);
        }
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// The headers of the entities the part is about, by what labels say.
    pub(super) fn lacking_of<'a>(
        &'a self,
        facts: &'a Facts<'_>,
    ) -> impl Iterator<Item = (&'a EntityRef, (ChainId, Sequence, EntryId))> + 'a {
        facts.labels.into_iter().flat_map(move |labels| {
            facts
                .entities
                .iter()
                .flat_map(|entities| entities.iter())
                .flat_map(move |entity| {
                    self.lacking(labels, entity)
                        .map(move |place| (entity, place))
                })
        })
    }

    /// The entries that a receipt under `root` names as removals, that this
    /// node does not hold, and that may be some.
    ///
    /// A signer that held a header alone names it, whatever it is. Such an
    /// entry can lie outside all that this node wants, and then no source gives
    /// it. A node of the owner says that it is no evidence, so no removal.
    pub(super) fn unheld_removals(&self, root: &Root) -> BTreeSet<EntryId> {
        let facts = self.facts(root, &Part::Evidence);
        let mut unheld = self.engine.unheld_removals(root);
        unheld.retain(|id| !facts.outside.iter().any(|spots| spots.has_id(id)));
        unheld
    }

    /// What this node knows of the headers for `part`.
    pub(super) fn facts(&self, root: &Root, part: &Part) -> Facts<'_> {
        let entities = match part {
            Part::Under(start) => Some(self.tree.followed(*root, start)),
            Part::These(these) => Some(Arc::new(these.clone())),
            Part::Of(Scope::Subject {
                ty,
                subject: Subject::Entity(id),
            }) => Some(Arc::new(BTreeSet::from([EntityRef {
                ty: ty.clone(),
                id: id.clone(),
            }]))),
            _ => None,
        };
        let mut outside = Vec::new();
        let mut walked = self.founded(root);
        for (held, extent) in self.walks.parts(root) {
            if part.is_within(held) {
                outside.push(&extent.outside);
                walked |= extent.walked;
            } else if let (Part::Under(start), Some(entities), true) =
                (held, &entities, extent.walked && !walked)
            {
                // NOTE(ts): what this part follows starts from what it is
                // about, and all of that is followed there too.
                let about: &BTreeSet<_> = match part {
                    Part::Under(start) => &BTreeSet::from([start.clone()]),
                    _ => entities,
                };
                walked |= about.is_subset(&self.tree.followed(*root, start));
            }
        }
        Facts {
            outside,
            labels: entities.as_ref().and_then(|_| self.walks.labels.get(root)),
            entities,
            walked,
        }
    }

    /// The headers of `chain` that none of `spots` has, by number.
    pub(super) fn unexplained<'a>(
        &'a self,
        spots: &'a [&'a Spots],
        chain: &'a ChainId,
    ) -> impl Iterator<Item = (Sequence, EntryId)> + 'a {
        // NOTE(ts): a number says something of one branch, so past a fork
        // only an id does.
        let fork = self.engine.fork_point(chain);
        let mut after = None;
        let before_fork = std::iter::from_fn(move || {
            loop {
                let (number, id) = self
                    .engine
                    .withheld(chain, after)
                    .next()
                    .filter(|(number, _)| fork.is_none_or(|fork| *number < fork))?;
                let end = spots
                    .iter()
                    .filter_map(|spots| spots.run_end(chain, number))
                    .max();
                after = Some(end.unwrap_or(number));
                if end.is_none() {
                    return Some((number, id));
                }
            }
        });
        let past_fork = fork.into_iter().flat_map(move |fork| {
            self.engine
                .withheld(chain, fork.previous())
                .filter(|(_, id)| !spots.iter().any(|spots| spots.has_id(id)))
        });
        before_fork.chain(past_fork)
    }

    /// The headers this node holds, and that a label says change `entity`.
    pub(super) fn lacking<'a>(
        &'a self,
        labels: &'a Labels,
        entity: &EntityRef,
    ) -> impl Iterator<Item = (ChainId, Sequence, EntryId)> + 'a {
        let spots = labels.of.get(entity);
        self.withheld_in(spots)
    }

    /// The headers this node holds alone that `spots` has.
    pub(super) fn withheld_in<'a>(
        &'a self,
        spots: Option<&'a Spots>,
    ) -> impl Iterator<Item = (ChainId, Sequence, EntryId)> + 'a {
        let runs = spots
            .into_iter()
            .flat_map(Spots::runs)
            .flat_map(|(chain, from, to)| {
                let fork = self.engine.fork_point(&chain);
                self.engine
                    .withheld(&chain, from.previous())
                    .take_while(move |(number, _)| {
                        *number <= to && fork.is_none_or(|fork| *number < fork)
                    })
                    .map(move |(number, id)| (chain, number, id))
            });
        let past = spots
            .into_iter()
            .flat_map(Spots::ids)
            .filter_map(|id| self.engine.kept(id))
            .filter(|kept| !kept.is_full())
            .map(|kept| (kept.chain, kept.number, kept.id));
        runs.chain(past)
    }

    /// What a node of the owner said of the entries of `chain` that this node
    /// does not hold.
    pub(super) fn told(&self, root: &Root, chain: &ChainId) -> Option<&Told> {
        self.walks.told.get(root)?.get(chain)
    }

    /// Whether the entries that end with `head`, as far as this node does not
    /// hold them, are known to be nothing to `part`.
    pub(super) fn is_told_of(&self, root: &Root, part: &Part, head: &ChainHead) -> bool {
        self.told(root, &head.chain)
            .filter(|told| told.head == *head)
            .is_some_and(|told| told_upto(told, part) >= Some(head.number))
    }

    /// Whether `number` comes after all that this node holds of `chain` under
    /// `root`.
    pub(super) fn is_past_held(&self, root: &Root, chain: &ChainId, number: Sequence) -> bool {
        let opening = self.engine.opening(chain);
        opening.is_none_or(|(_, of)| of != *root)
            || self
                .engine
                .last(chain)
                .is_none_or(|last| last.number < number)
    }

    /// The first number to ask about of the entries that end with `head`, when
    /// this node does not hold them and `told` is what it was told. That is
    /// after what was said for each of `parts`: of what one was not told of, it
    /// asks again.
    pub(super) fn first_untold(
        &self,
        root: &Root,
        parts: &[Part],
        told: Option<&Told>,
        head: &ChainHead,
    ) -> Option<Sequence> {
        let from = self.unheld(root, head)?;
        // NOTE(ts): two receipts can name two branches at one number.
        let told = told.filter(|told| told.head == *head || told.head.number < head.number);
        let least = told.and_then(|told| parts.iter().map(|part| told_upto(told, part)).min()?);
        let next = least.map_or(Some(Sequence::FIRST), Sequence::next)?;
        Some(next.max(from)).filter(|from| *from <= head.number)
    }

    /// Of each chain that a receipt names further than this node holds it, the
    /// first number that the next walk asks about.
    pub(super) fn untold(&self, root: &Root) -> BTreeMap<ChainId, Sequence> {
        let parts = self.walks.asked_parts(root);
        self.engine
            .reported(root)
            .filter_map(|head| {
                let told = self.told(root, &head.chain);
                let from = self.first_untold(root, &parts, told, head)?;
                Some((head.chain, from))
            })
            .collect()
    }

    /// Whether the next walk begins further on in some chain than one that
    /// began at `began`, and further back in none.
    pub(super) fn is_further(&self, root: &Root, began: &BTreeMap<ChainId, Sequence>) -> bool {
        let now = self.untold(root);
        // NOTE(ts): of a chain that a receipt named only since, this walk asked
        // from the first number that is not held.
        let since = self.engine.reported(root).filter_map(|head| {
            let is_new = !began.contains_key(&head.chain);
            let from = self.unheld(root, head).filter(|_| is_new)?;
            Some((head.chain, from))
        });
        let mut is_further = false;
        for (chain, was) in began
            .iter()
            .map(|(chain, from)| (*chain, *from))
            .chain(since)
        {
            // `None` is that nothing is left to ask about.
            let now = now.get(&chain);
            if now.is_some_and(|now| *now < was) {
                return false;
            }
            is_further |= now.is_none_or(|now| *now > was);
        }
        is_further
    }

    /// The first number of the head's chain that this node lacks, when it
    /// lacks all from there up to the head.
    ///
    /// A receipt can name a chain of another root. It is unheld here from its
    /// first entry on, whatever this node holds there.
    pub(super) fn unheld(&self, root: &Root, head: &ChainHead) -> Option<Sequence> {
        let opening = self.engine.opening(&head.chain);
        if opening.is_some_and(|(_, of)| of != *root) {
            return Some(Sequence::FIRST);
        }
        if self.engine.fork_point(&head.chain).is_some() {
            return None;
        }
        self.engine
            .last(&head.chain)
            .map_or(Some(Sequence::FIRST), |last| last.number.next())
            .filter(|from| *from <= head.number)
    }

    /// Whether nothing between two numbers of `chain` is a header alone or
    /// not held under `root`, so two runs that end and start there are one.
    pub(super) fn joins(
        &self,
        root: &Root,
        chain: &ChainId,
        end: Sequence,
        start: Sequence,
    ) -> bool {
        joins(&self.engine, root, chain, end, start)
    }

    /// What a change does to where its entity is, as this build reads it.
    pub(in crate::node) fn placing(&self, kept: &Kept) -> Option<Placing> {
        let change = change_of(kept)?;
        let entity = change.entity()?;
        let container = self.build.container(&entity.ty);
        Some(Placing {
            into: container.and_then(|container| container.set_by(&entity.id, &change.edit)),
            is_known: container.is_some(),
            entity,
        })
    }

    /// What `entity` can be in whatever its fields say.
    pub(super) fn placed_by_id(&self, entity: &EntityRef) -> Option<EntityRef> {
        self.build.container(&entity.ty)?.of(&entity.id, None)
    }

    /// Notes in the tree what a label says of where an entity was.
    pub(in crate::node) fn follow(&mut self, root: Root, placing: &Placing) {
        let by_id = self.placed_by_id(&placing.entity);
        for into in by_id.iter().chain(&placing.into) {
            self.tree.place(root, placing.entity.clone(), into.clone());
        }
    }

    /// Takes in the labels that were noted before this node was opened. One
    /// from a source that did not know what the entity is contained in says
    /// nothing to a build that does, so its header is unexplained again.
    pub(in crate::node) fn read_labels(&mut self) {
        let roots: Vec<_> = self.walks.labels.keys().copied().collect();
        for root in roots {
            let unread = self
                .walks
                .labels
                .get_mut(&root)
                .map(|labels| std::mem::take(&mut labels.unread))
                .unwrap_or_default();
            let known: Vec<_> = unread
                .into_iter()
                .filter(|(what, _)| !self.is_blind(what.as_ref()))
                .collect();
            self.take_labels(root, &known);
        }
    }
}
