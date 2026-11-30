//! Who does one piece of work: the line of candidates for one item.
//!
//! The line reads only data every holder has: the item's id, the candidates
//! offered on the item's anchor, and the cost each offer states. Two nodes
//! holding the same offers therefore compute the same line.

use std::{collections::BTreeSet, sync::Arc};

use sha2::{Digest as _, Sha256};

use crate::NodeId;

/// A node and one resource it would use, with what the offer says it costs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub node: NodeId,
    pub resource: Arc<str>,
    pub cost: u32,
}

/// The candidates for one item, first in line first.
///
/// Lowest cost goes first. Equal costs are ordered by a hash of the item, the
/// node and the resource, so across many items they share the work evenly and
/// every holder still picks the same one for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line(Vec<Candidate>);

/// Where a node stands in a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// How many candidates of other nodes go first.
    pub ahead: usize,
    /// The resource the node would use: that of its first candidate.
    pub resource: Arc<str>,
}

impl Line {
    #[must_use]
    pub fn for_item(item: &str, candidates: impl IntoIterator<Item = Candidate>) -> Self {
        let mut ordered = candidates.into_iter().collect::<Vec<_>>();
        ordered.sort_by_cached_key(|candidate| (candidate.cost, tie_break(item, candidate)));
        Self(ordered)
    }

    #[must_use]
    pub fn candidates(&self) -> &[Candidate] {
        &self.0
    }

    /// Returns where `node` stands once the candidates of every node in
    /// `passed` are taken out of the line, or `None` when `node` offered
    /// nothing.
    ///
    /// `passed` holds the nodes whose claims ran out: all of a node's
    /// candidates leave, because a node that went away took every resource
    /// with it.
    #[must_use]
    pub fn place(&self, node: NodeId, passed: &BTreeSet<NodeId>) -> Option<Place> {
        self.0
            .iter()
            .filter(|candidate| !passed.contains(&candidate.node))
            .enumerate()
            .find(|(_, candidate)| candidate.node == node)
            .map(|(ahead, candidate)| Place {
                ahead,
                resource: Arc::clone(&candidate.resource),
            })
    }
}

fn tie_break(item: &str, candidate: &Candidate) -> [u8; 32] {
    let node = candidate.node.to_string();
    let mut hash = Sha256::new();
    // NOTE(ts): each part is prefixed with its length, so no two triples
    // hash the same bytes.
    for part in [item, node.as_str(), &candidate.resource] {
        hash.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(node: NodeId, resource: &str, cost: u32) -> Candidate {
        Candidate {
            node,
            resource: Arc::from(resource),
            cost,
        }
    }

    #[test]
    fn lowest_cost_is_first_whatever_order_the_offers_arrived_in() {
        let (gpu, laptop, phone) = (NodeId::new(), NodeId::new(), NodeId::new());
        let offers = [
            candidate(phone, "cpu", 9),
            candidate(gpu, "gpu", 1),
            candidate(laptop, "cpu", 4),
        ];
        let line = Line::for_item("p7", offers.clone());
        let reversed = Line::for_item("p7", offers.into_iter().rev());
        assert_eq!(line, reversed);
        assert_eq!(
            line.candidates()
                .iter()
                .map(|candidate| candidate.node)
                .collect::<Vec<_>>(),
            [gpu, laptop, phone]
        );
    }

    #[test]
    fn equal_costs_split_items_between_candidates() {
        let (left, right) = (NodeId::new(), NodeId::new());
        let first_for = |item: &str| {
            Line::for_item(
                item,
                [candidate(right, "cpu", 3), candidate(left, "cpu", 3)],
            )
            .candidates()
            .first()
            .map(|candidate| candidate.node)
        };
        let firsts = (0..64)
            .map(|index| first_for(&format!("photo-{index}")))
            .collect::<Vec<_>>();
        assert!(
            firsts.contains(&Some(left)) && firsts.contains(&Some(right)),
            "one candidate was first for all 64 items"
        );
    }

    #[test]
    fn a_node_that_passed_takes_all_its_resources_out_of_the_line() {
        let (gpu, laptop) = (NodeId::new(), NodeId::new());
        let line = Line::for_item(
            "p7",
            [
                candidate(gpu, "gpu", 1),
                candidate(gpu, "cpu", 2),
                candidate(laptop, "cpu", 4),
            ],
        );
        assert_eq!(
            line.place(laptop, &BTreeSet::new())
                .map(|place| place.ahead),
            Some(2),
            "a node with two resources stands in line twice"
        );
        assert_eq!(
            line.place(laptop, &BTreeSet::from([gpu])),
            Some(Place {
                ahead: 0,
                resource: Arc::from("cpu")
            })
        );
        assert_eq!(line.place(NodeId::new(), &BTreeSet::new()), None);
    }
}
