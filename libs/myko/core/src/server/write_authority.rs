//! The write gate: whether the writer of a mutation may make it.
//!
//! Every mutation entry point names its writer. The check runs in
//! `validate_plan`, under the server's access gate, and reads the caller's
//! access as of that moment. A checked write holds the gate exclusively from
//! its check to its admission, and a write that can change ancestry holds it
//! shared, so no check reads ancestry a concurrent write is changing, in
//! root or in any partition.

use std::{cell::RefCell, collections::HashMap, marker::PhantomData, sync::Arc};

use myko_auth::{Access, AuthSession, Content, EntityAction, RowDenied, RowSide};

use super::ProposedState;
use crate::{
    core::item::AnyItem,
    relationship::{AccessTree, FkExtractor, RowLookup, row_allows_under, sealed},
    store::Whole,
};

/// Who is writing. Required by every mutation entry point, with no default,
/// so a new write path cannot forget to answer.
#[derive(Clone, Debug)]
pub enum WriteAuthority {
    /// Server-originated: sagas, startup, replication, relationship
    /// cascades. `reason` is static so call sites are greppable.
    System { reason: &'static str },
    /// On behalf of an external caller. Holds the session, not a snapshot,
    /// so access is read when the write commits.
    Caller(AuthSession),
}

impl WriteAuthority {
    /// The writer for a request: its session, or the system for an internal
    /// request that carries none.
    #[must_use]
    pub fn of_request(auth: Option<&AuthSession>, internal: &'static str) -> Self {
        auth.map_or(Self::System { reason: internal }, |session| {
            Self::Caller(session.clone())
        })
    }

    /// The person who writes, when the session names one and still holds.
    pub(crate) fn user(&self) -> Option<crate::identity::UserId> {
        let Self::Caller(session) = self else {
            return None;
        };
        session.check().ok()?;
        let user = session.identity()?.user_id.clone();
        user.filter(|id| !id.as_ref().is_empty())
    }

    /// Whether two writers are the same writer.
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::System { reason: a }, Self::System { reason: b }) => a == b,
            (Self::Caller(a), Self::Caller(b)) => a.id() == b.id(),
            _ => false,
        }
    }

    /// Whether this writer's writes to protected rows are checked.
    fn restricted(&self) -> bool {
        matches!(self, Self::Caller(session) if session.access().is_some())
    }

    /// Whether a write of `items` by this writer must exclude every other
    /// write that can change what it checks.
    pub(crate) fn checks<'a>(&self, mut items: impl Iterator<Item = &'a Arc<dyn AnyItem>>) -> bool {
        let tree = AccessTree::registered();
        tree.protects_anything()
            && self.restricted()
            && items.any(|item| tree.is_protected(item.entity_type()))
    }
}

/// Whether writing `items` can change a decision a concurrent checked write
/// depends on.
pub fn affects_access<'a>(mut items: impl Iterator<Item = &'a Arc<dyn AnyItem>>) -> bool {
    let tree = AccessTree::registered();
    tree.protects_anything() && items.any(|item| tree.affects_access(item.entity_type()))
}

/// Whether writing `items` can lead to a write for which [`affects_access`]
/// holds. That one runs inside this one.
pub fn reaches_access<'a>(mut items: impl Iterator<Item = &'a Arc<dyn AnyItem>>) -> bool {
    let tree = AccessTree::registered();
    tree.protects_anything() && items.any(|item| tree.reaches_access(item.entity_type()))
}

thread_local! {
    static WRITERS: RefCell<Vec<WriteAuthority>> = const { RefCell::new(Vec::new()) };
}

/// The writer of the mutations submitted on this thread while it lives.
/// The mutation pipeline hops through partitions and causal queues on the
/// writer's thread; the scope carries the writer to `validate_plan` there.
pub struct WriterScope(PhantomData<*const ()>);

impl WriterScope {
    pub(crate) fn enter(writer: &WriteAuthority) -> Self {
        WRITERS.with(|writers| writers.borrow_mut().push(writer.clone()));
        Self(PhantomData)
    }
}

impl Drop for WriterScope {
    fn drop(&mut self) {
        WRITERS.with(|writers| writers.borrow_mut().pop());
    }
}

pub fn current_writer() -> Option<WriteAuthority> {
    WRITERS.with(|writers| writers.borrow().last().cloned())
}

/// A refused row write, with whether the caller may know the row exists.
#[derive(Clone, Debug)]
pub struct WriteDenied {
    pub denied: RowDenied,
    /// The caller cannot read the refused row, so it is reported as missing.
    pub concealed: bool,
}

impl std::fmt::Display for WriteDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.concealed {
            write!(
                f,
                "{} not found: {}",
                self.denied.entity_type, self.denied.id
            )
        } else {
            write!(f, "forbidden: {}", self.denied)
        }
    }
}

/// A written row's latest admitted value, or `None` when it has none.
/// A write applied after its admission is checked against this rather
/// than a store that may still lag the writes admitted before it.
pub type AdmittedRow<'a> = dyn Fn(&Arc<dyn AnyItem>) -> Option<Arc<dyn AnyItem>> + 'a;

/// The refusal of a write that reached the rows without a writer.
fn unnamed_writer(proposed: &ProposedState<'_>, tree: &AccessTree) -> WriteDenied {
    let (entity_type, id) = proposed
        .upserts
        .iter()
        .chain(proposed.deletes)
        .find(|row| tree.is_protected(row.entity_type()))
        .map_or_else(
            || ("mutation", Arc::from("")),
            |row| (row.entity_type(), row.id()),
        );
    WriteDenied {
        denied: RowDenied {
            entity_type,
            id,
            action: EntityAction::Write,
            side: RowSide::Stored,
        },
        concealed: false,
    }
}

/// Checked per protected row:
///
/// - upsert of a stored row: write on its stored content, and write on the
///   content the write leaves it with, resolved against the proposal;
/// - upsert of a new row: write on the content it is created with;
/// - delete: delete on the stored content.
///
/// A row under several parents needs the action on every one.
pub fn authorize_rows(
    writer: Option<&WriteAuthority>,
    admitted: Option<&AdmittedRow<'_>>,
    proposed: &ProposedState<'_>,
) -> Result<(), WriteDenied> {
    if matches!(writer, Some(WriteAuthority::System { .. })) {
        return Ok(());
    }
    let tree = AccessTree::registered();
    let protected = |row: &&Arc<dyn AnyItem>| tree.is_protected(row.entity_type());
    if !tree.protects_anything()
        || !proposed
            .upserts
            .iter()
            .chain(proposed.deletes)
            .any(|row| protected(&row))
    {
        return Ok(());
    }
    let session = match writer {
        Some(WriteAuthority::System { .. }) => return Ok(()),
        Some(WriteAuthority::Caller(session)) => session,
        // Every entry point names its writer; reaching here without one
        // is a pipeline bug, refused rather than trusted.
        None => return Err(unnamed_writer(proposed, tree)),
    };
    let Some(access) = session.access() else {
        return Ok(());
    };
    let upserts: Vec<_> = proposed.upserts.iter().filter(protected).collect();
    let deletes: Vec<_> = proposed.deletes.iter().filter(protected).collect();
    // Where each row sits, stored and as the write leaves it, read between
    // steps. The rules are asked after the read.
    let (upserts, deletes) = proposed.registry.whole(|whole| {
        let whole = &Admitted {
            whole,
            server: proposed.server,
        };
        let stored = |row: &Arc<dyn AnyItem>| {
            admitted
                .map_or_else(
                    || whole.row(row.entity_type(), &row.id()),
                    |admitted| admitted(row),
                )
                .map(|stored| {
                    let content = tree.content_of(stored.as_ref(), whole);
                    (stored, content)
                })
        };
        let after = Proposed {
            state: proposed,
            whole,
        };
        let upserts: Vec<_> = upserts
            .iter()
            .map(|row| (*row, stored(row), tree.content_of(row.as_ref(), &after)))
            .collect();
        let deletes: Vec<_> = deletes
            .iter()
            .map(|row| {
                stored(row).unwrap_or_else(|| {
                    let content = tree.content_of(row.as_ref(), whole);
                    ((*row).clone(), content)
                })
            })
            .collect();
        (upserts, deletes)
    });
    for (row, stored, destination) in &upserts {
        if let Some((stored, content)) = stored {
            check(
                &access,
                EntityAction::Write,
                stored,
                content,
                RowSide::Stored,
            )?;
            if content == destination && !tree.has_row_rules() {
                continue;
            }
        }
        check(
            &access,
            EntityAction::Write,
            row,
            destination,
            RowSide::Destination,
        )?;
    }
    for (stored, content) in &deletes {
        check(
            &access,
            EntityAction::Delete,
            stored,
            content,
            RowSide::Stored,
        )?;
    }
    Ok(())
}

fn check(
    access: &Access,
    action: EntityAction,
    row: &Arc<dyn AnyItem>,
    content: &Content,
    side: RowSide,
) -> Result<(), WriteDenied> {
    if row_allows_under(access, action, row.as_ref(), content) {
        return Ok(());
    }
    Err(WriteDenied {
        denied: RowDenied {
            entity_type: row.entity_type(),
            id: row.id(),
            action,
            side,
        },
        concealed: !row_allows_under(access, EntityAction::Read, row.as_ref(), content),
    })
}

/// The stores between steps with every write that is admitted where the
/// check runs. A partition applies some writes after their admission, and
/// their events are written by then. A check holds the access gate alone, so
/// no write that a check reads is between its admission and its end, and
/// these rows are the rows in the order of their events.
struct Admitted<'a> {
    whole: &'a Whole<'a>,
    server: Option<&'a super::MykoServerContext>,
}

impl Admitted<'_> {
    fn rows(&self, entity_type: &str) -> Vec<Arc<dyn AnyItem>> {
        let stored = || self.whole.rows(entity_type);
        match self.server {
            Some(server) => server.admitted_rows(entity_type, stored),
            None => stored(),
        }
    }
}

impl sealed::Sealed for Admitted<'_> {}

impl RowLookup for Admitted<'_> {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        let stored = || self.whole.row(entity_type, id);
        match self.server {
            Some(server) => server.admitted_row(entity_type, &Arc::from(id), stored),
            None => stored(),
        }
    }

    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>> {
        match self.server {
            Some(server) if server.admits_ahead(entity_type) => self
                .rows(entity_type)
                .into_iter()
                .filter(|join| fk(join.as_any()).is_some_and(|key| &*key == id))
                .collect(),
            _ => self.whole.referencing(entity_type, fk, id),
        }
    }
}

/// The admitted rows with the write laid over them, so that a parent or join
/// created in the same write counts.
struct Proposed<'a> {
    state: &'a ProposedState<'a>,
    whole: &'a Admitted<'a>,
}

impl Proposed<'_> {
    fn written<'s>(
        rows: &'s [Arc<dyn AnyItem>],
        entity_type: &'s str,
    ) -> impl Iterator<Item = &'s Arc<dyn AnyItem>> {
        rows.iter()
            .filter(move |row| row.entity_type() == entity_type)
    }
}

impl sealed::Sealed for Proposed<'_> {}

impl RowLookup for Proposed<'_> {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        let named = |row: &&Arc<dyn AnyItem>| &*row.id() == id;
        if let Some(row) = Self::written(self.state.upserts, entity_type).find(named) {
            return Some(row.clone());
        }
        if Self::written(self.state.deletes, entity_type).any(|row| named(&row)) {
            return None;
        }
        self.whole.row(entity_type, id)
    }

    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>> {
        let mut rows: HashMap<Arc<str>, Arc<dyn AnyItem>> = self
            .whole
            .rows(entity_type)
            .into_iter()
            .map(|row| (row.id(), row))
            .collect();
        for row in Self::written(self.state.deletes, entity_type) {
            rows.remove(&row.id());
        }
        for row in Self::written(self.state.upserts, entity_type) {
            rows.insert(row.id(), row.clone());
        }
        rows.into_values()
            .filter(|join| fk(join.as_any()).is_some_and(|key| &*key == id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoreRegistry;

    pub mod shelf {
        #[allow(clippy::wildcard_imports)]
        use crate::prelude::*;
        #[myko_item(securable)]
        pub struct WaShelf {
            pub name: String,
        }
    }
    pub mod book {
        use super::shelf::{WaShelf, WaShelfId};
        #[allow(clippy::wildcard_imports)]
        use crate::prelude::*;
        #[myko_item]
        pub struct WaBook {
            #[belongs_to(WaShelf)]
            pub shelf_id: WaShelfId,
        }
    }
    use book::WaBook;
    use shelf::WaShelf;

    /// How many shelves the book of `upserts` sits on once `upserts` and
    /// `deletes` are written over `registry`.
    fn shelves(
        registry: &Arc<StoreRegistry>,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
    ) -> Option<usize> {
        let state = ProposedState {
            server: None,
            request: None,
            registry,
            host_id: crate::prelude::Uuid::nil(),
            upserts,
            deletes,
        };
        let book = upserts.iter().find(|row| row.entity_type() == "WaBook")?;
        let content = registry.whole(|whole| {
            let whole = &Admitted {
                whole,
                server: None,
            };
            let after = Proposed {
                state: &state,
                whole,
            };
            AccessTree::registered().content_of(book.as_ref(), &after)
        });
        match content {
            Content::Under(paths) => Some(paths.len()),
            Content::Unprotected => None,
        }
    }

    /// A write is checked where it leaves its rows. A book sits on the shelf
    /// that the same write creates, and on no shelf that the same write
    /// takes away.
    #[test]
    fn a_row_is_checked_under_the_parents_as_its_write_leaves_them() {
        let registry = Arc::new(StoreRegistry::new());
        let shelf: Arc<dyn AnyItem> = Arc::new(WaShelf {
            id: "s".into(),
            name: "s".into(),
        });
        let book: Arc<dyn AnyItem> = Arc::new(WaBook {
            id: "b".into(),
            shelf_id: "s".into(),
        });
        let alone = std::slice::from_ref(&book);
        assert_eq!(shelves(&registry, alone, &[]), Some(0));
        let both = [shelf.clone(), book.clone()];
        assert_eq!(shelves(&registry, &both, &[]), Some(1));
        let store = registry.get_or_create("WaShelf");
        registry.step(["WaShelf"], || {
            drop(store.insert(shelf.id(), shelf.clone()));
        });
        assert_eq!(shelves(&registry, alone, &[]), Some(1));
        assert_eq!(shelves(&registry, alone, &[shelf]), Some(0));
    }
}
