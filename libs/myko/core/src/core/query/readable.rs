//! The read gate: which rows of a protected type a request may see.
//!
//! Rows are filtered where a request-scoped read obtains them, so windows,
//! counts, by-id lookups and everything derived from a query see only
//! readable rows and nothing downstream filters again. A denied row is
//! indistinguishable from a missing one.

use std::sync::Arc;

use hyphae::{
    CellMap, Gettable, InnerJoinExt, MapExt, MapQuery, Materialize, ProjectCellExt, SelectExt,
};
use myko_auth::{Access, AuthSession, EntityAction};

use super::FilteredCellMap;
use crate::{
    core::item::AnyItem,
    relationship::{AccessTree, AncestryIndex, RowLookup, row_allows, row_allows_under},
    store::StoreRegistry,
};

/// Identifies a set of callers whose row decisions agree everywhere, so
/// they can share one filtered graph. Part of every graph cache key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadPartition(u128);

impl std::fmt::Display for ReadPartition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// What a request may read, as of the policy revision it was resolved at.
#[derive(Clone, Debug)]
pub enum ReadAccess {
    /// Internal requests, authorizers that do not restrict rows, and
    /// applications with no protected type. Graphs carry no filter node.
    Unrestricted,
    Restricted {
        access: Arc<Access>,
        partition: ReadPartition,
    },
}

impl ReadAccess {
    /// Resolve the caller's access now. A subscription keeps the graph built
    /// from this value; rebinding on a policy change resolves it again and
    /// compares [`Self::partition`].
    #[must_use]
    pub fn of(auth: Option<&AuthSession>) -> Self {
        let tree = AccessTree::registered();
        if !tree.protects_anything() {
            return Self::Unrestricted;
        }
        let Some(access) = auth.and_then(AuthSession::access) else {
            return Self::Unrestricted;
        };
        if access.is_unrestricted() {
            return Self::Unrestricted;
        }
        // A caller that reads every protected row (an admin) filters
        // nothing, so it keeps the shared unfiltered graphs. Row rules can
        // narrow any caller, so they rule this out.
        if !tree.has_row_rules()
            && tree
                .protected_types()
                .all(|entity_type| access.reads_every_row(entity_type))
        {
            return Self::Unrestricted;
        }
        // Row rules see `who`, which the access fingerprint leaves out.
        let partition = ReadPartition(if tree.has_row_rules() {
            myko_auth::fingerprint(&(access.fingerprint(), access.who()))
        } else {
            access.fingerprint()
        });
        Self::Restricted { access, partition }
    }

    #[must_use]
    pub const fn partition(&self) -> Option<ReadPartition> {
        match self {
            Self::Unrestricted => None,
            Self::Restricted { partition, .. } => Some(*partition),
        }
    }

    /// The access to filter `entity_type` by, `None` when its rows pass
    /// unfiltered.
    #[must_use]
    pub fn filtering(&self, entity_type: &str) -> Option<&Arc<Access>> {
        match self {
            Self::Restricted { access, .. }
                if AccessTree::registered().is_protected(entity_type) =>
            {
                Some(access)
            }
            _ => None,
        }
    }
}

/// `source` restricted to the rows of `entity_type` the caller may read.
///
/// Joins each row with its shared ancestry entry; a row whose ancestry is
/// not derived yet is withheld until it is (fail closed).
#[must_use]
pub fn readable(
    source: FilteredCellMap,
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> FilteredCellMap {
    let Some(access) = read.filtering(entity_type) else {
        return source;
    };
    let Some(contents) = AccessTree::registered()
        .protected_name(entity_type)
        .and_then(|name| AncestryIndex::new(registry.clone()).contents(name))
    else {
        return CellMap::new().lock();
    };
    let access = access.clone();
    // A materialized join indexes the entire right side for every distinct query.
    // Watch individual ancestry keys for selective queries, keeping the bulk join
    // for broad reads where a reactive cell per row costs more. The initial sizes
    // only choose a plan; both plans follow changes on either side.
    let candidates = source.size().materialize().get();
    if candidates <= contents.size().materialize().get() / 4 {
        return source
            .project_cell(move |id, row| {
                let access = access.clone();
                let id = id.clone();
                let row = row.clone();
                contents
                    .get(&id)
                    .materialize()
                    .map(move |content| {
                        let content = content.as_ref()?;
                        row_allows_under(&access, EntityAction::Read, row.as_ref(), content)
                            .then(|| (id.clone(), row.clone()))
                    })
                    .materialize()
            })
            .materialize();
    }
    source
        .inner_join(contents)
        .select(move |(row, content)| {
            row_allows_under(&access, EntityAction::Read, row.as_ref(), content)
        })
        .map_values(|_, (row, _): &(Arc<dyn AnyItem>, _)| row.clone())
        .materialize()
}

/// The point form of [`readable`], for one-shot reads.
#[must_use]
pub fn readable_row(row: &dyn AnyItem, read: &ReadAccess, rows: &dyn RowLookup) -> bool {
    read.filtering(row.entity_type())
        .is_none_or(|access| row_allows(access, EntityAction::Read, row, rows))
}
