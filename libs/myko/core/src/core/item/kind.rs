//! Which rows leave a node: the kind of a type.
//!
//! A type says nothing of it, except `transient`. With which rows a row is
//! copied to another node follows from the securable tree, which the
//! permission check reads too (see
//! [`relationship::ancestry`](crate::relationship::ancestry)). A securable
//! row is the boundary for both: who is given the topmost securable row above
//! a row is given the row.
//!
//! | The type | Where a row sits | Leaves the node |
//! |---|---|---|
//! | `securable`, and no other securable type is above it | Under a root that is the row itself. | To the nodes that are given that root. |
//! | A field leads to such a type | Under the root of the row that the field names. | With that root. |
//! | The same, and the row names no such row, or one that the store does not have, or rows under different roots | Under the root of the node's owner. | To no node of another principal. |
//! | None of them | Under the root of the node's owner. | To no node of another principal. |
//! | `transient` | Nowhere. No store gets it. | Never by a store. |
//!
//! A securable type whose rows name rows of the same type, as a folder in a
//! folder does, is a root type when no other securable type is above it. Each
//! of its rows is a root then, and a row is not copied with the one that it
//! names. The permission check reads that link all the same.
//!
//! A row keeps the root of its first write. So a row that is written before
//! the row that it names, or that names it only later, stays under the root
//! of the node's owner, and a node that is given the other root does not get
//! it. A store counts such rows and says so in its health. Write the parent
//! first, and name it in the first write of the row.
//!
//! A field leads to a type when it has a `#[belongs_to(..)]` that is in the
//! tree, or `#[securable_via(Parent)]`. The second one names a row and removes
//! nothing with it, so the field can be an `Option`. A type that only a join
//! reaches, `#[securable_via(Join, child -> parent)]` on the type, is under
//! the root of the node's owner: the permission check reads the join, and no
//! row is placed by it.
//!
//! ```
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item(securable)]
//!     pub struct Plan {
//!         pub name: String,
//!     }
//! }
//! mod step {
//!     use super::plan::{Plan, PlanId};
//!     use myko::prelude::*;
//!
//!     #[myko_item]
//!     pub struct Step {
//!         #[belongs_to(Plan)]
//!         pub plan_id: PlanId,
//!     }
//! }
//! mod file {
//!     use super::plan::{Plan, PlanId};
//!     use myko::prelude::*;
//!
//!     /// Stays when its plan is removed, and can have none.
//!     #[myko_item]
//!     pub struct File {
//!         #[securable_via(Plan)]
//!         pub plan_id: Option<PlanId>,
//!     }
//! }
//! mod draft {
//!     use myko::prelude::*;
//!
//!     #[myko_item]
//!     pub struct Draft {}
//! }
//! # fn main() {
//! use myko::item::{SharedAt, TypeKind, root_types, type_kind};
//! assert_eq!(type_kind("Plan"), TypeKind::Shared(SharedAt::Root));
//! assert_eq!(type_kind("Step"), TypeKind::Shared(SharedAt::Below));
//! assert_eq!(root_types("Step"), ["Plan"]);
//! assert_eq!(root_types("File"), ["Plan"]);
//! assert_eq!(type_kind("Draft"), TypeKind::Local);
//! # }
//! ```
//!
//! # A row keeps its root
//!
//! The root of a row is found when its owner first writes it, from the row as
//! it is then, and it stays. A store refuses no write for it. So two things
//! can be otherwise than the table says:
//!
//! - A row that was written before its parent, or with none, is under the
//!   root of the node's owner. When it names a parent under a securable root
//!   later, it stays where it is, and whoever is given that root does not get
//!   the row. The store counts such rows by type and logs each type once.
//! - A row under a securable root that names another parent later, or none,
//!   stays under that root. Only when a node of another principal holds the
//!   root is such a write refused, since that node would go on reading a row
//!   that the permission check no longer puts there.
//!
//! # Transient
//!
//! No store has a transient row, so none removes a stored row with it.
//! `#[belongs_to(..)]` and `#[owns_many(..)]` remove a row with its parent. A
//! transient type that owns a stored one does not compile:
//!
//! ```compile_fail,E0080
//! # pub use myko::*;
//! mod mark {
//!     use myko::prelude::*;
//!
//!     #[myko_item]
//!     pub struct Mark {}
//! }
//! mod cursor {
//!     use super::mark::{Mark, MarkId};
//!     use myko::prelude::*;
//!
//!     /// No store has it, and it would take stored rows along.
//!     #[myko_item(transient)]
//!     pub struct Cursor {
//!         #[owns_many(Mark)]
//!         pub marks: Vec<MarkId>,
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! A stored type that belongs to a transient one is refused when a program
//! starts: [`validate_type_kinds`] asks it of all types that are linked. A
//! server and a client call it before they do anything.

use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use super::traits::registered_entity_types;
use crate::relationship::{AccessTree, Relation, Way, iter_relations};

/// Which rows of a type leave the node, see the [module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeKind {
    /// A row can be under the root of a securable row.
    Shared(SharedAt),
    /// Every row is under the root of the node's owner.
    Local,
    Transient,
}

/// Where the root of a row of a shared type is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedAt {
    /// A row that names no parent under a root is a root itself.
    Root,
    /// A row is under the root of the parent that it names.
    Below,
}

/// Says that no store gets a row of the type, generated by
/// `#[myko_item(transient)]`.
pub struct TransientRegistration {
    pub entity_type: &'static str,
}
inventory::collect!(TransientRegistration);

fn transient() -> &'static HashSet<&'static str> {
    static LINKED: OnceLock<HashSet<&'static str>> = OnceLock::new();
    LINKED.get_or_init(|| {
        let linked = inventory::iter::<TransientRegistration>.into_iter();
        linked
            .map(|registration| registration.entity_type)
            .collect()
    })
}

fn kind_in(tree: &AccessTree, is_transient: bool, entity_type: &str) -> TypeKind {
    if is_transient {
        TypeKind::Transient
    } else if tree.is_root_type(entity_type) {
        TypeKind::Shared(SharedAt::Root)
    } else if tree.root_types(entity_type).is_empty() {
        TypeKind::Local
    } else {
        TypeKind::Shared(SharedAt::Below)
    }
}

/// The kind of `entity_type`. A type that is not registered is
/// [`TypeKind::Local`].
#[must_use]
pub fn type_kind(entity_type: &str) -> TypeKind {
    // Asked for each write, so it is one look in a map.
    static KINDS: OnceLock<HashMap<&'static str, TypeKind, ahash::RandomState>> = OnceLock::new();
    let kinds = KINDS.get_or_init(|| {
        let tree = AccessTree::registered();
        let transient = transient();
        let types = registered_entity_types().chain(transient.iter().copied());
        types
            .map(|ty| (ty, kind_in(tree, transient.contains(ty), ty)))
            .filter(|(_, kind)| *kind != TypeKind::Local)
            .collect()
    });
    kinds.get(entity_type).copied().unwrap_or(TypeKind::Local)
}

/// The types of the root rows that a row of `entity_type` can be under. Empty
/// for a type whose rows are all under the root of the node's owner.
#[must_use]
pub fn root_types(entity_type: &str) -> &'static [&'static str] {
    AccessTree::registered().root_types(entity_type)
}

/// The fields of `entity_type` that name a parent which can be under the root
/// of a securable row. A store reads them from the row to find its root. A
/// root type has none: each of its rows is a root.
#[must_use]
pub fn ways(entity_type: &str) -> &'static [Way] {
    let tree = AccessTree::registered();
    if tree.is_root_type(entity_type) {
        return &[];
    }
    tree.ways(entity_type)
}

/// Why a removal would take along a stored row with a transient one, for each
/// `(child, how, parent)` where the child is removed with its parent.
fn transient_faults<'a>(
    transient: &HashSet<&str>,
    removals: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> Vec<String> {
    let mut faults: Vec<_> = removals
        .into_iter()
        .filter(|(child, _, parent)| transient.contains(parent) && !transient.contains(child))
        .map(|(child, how, parent)| {
            format!(
                "`{child}` is stored and {how} `{parent}`, which is transient. No store has a \
                 `{parent}`, so none removes the `{child}` with it"
            )
        })
        .collect();
    faults.sort_unstable();
    faults.dedup();
    faults
}

/// Checks the kinds of all types that are linked: no stored row is removed
/// with a transient one.
///
/// # Errors
///
/// Names each relation that would do so.
pub fn validate_type_kinds() -> anyhow::Result<()> {
    let removals = iter_relations().filter_map(|registration| match registration.relation {
        Relation::BelongsTo {
            local_type,
            foreign_type,
            ..
        } => Some((local_type, "belongs to", foreign_type)),
        Relation::OwnsMany {
            local_type,
            foreign_type,
            ..
        } => Some((foreign_type, "is owned by", local_type)),
        Relation::EnsureFor { .. } => None,
    });
    let faults = transient_faults(transient(), removals);
    if faults.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", faults.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::transient_faults;

    #[test]
    fn a_stored_row_does_not_go_with_a_transient_parent() {
        let transient = HashSet::from(["Cursor", "Trail"]);
        let faults = transient_faults(
            &transient,
            [
                ("Mark", "belongs to", "Cursor"),
                ("Mark", "belongs to", "Cursor"),
                ("Trail", "belongs to", "Cursor"),
                ("Cursor", "is owned by", "Mark"),
                ("Mark", "is owned by", "Plan"),
            ],
        );
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert!(
            faults
                .iter()
                .all(|fault| fault.contains("`Mark` is stored"))
        );
    }
}
