//! The write gate: whether the writer of a mutation may make it.
//!
//! Every mutation entry point names its writer. The check runs in
//! `validate_plan`, under the server's access gate, and reads the caller's
//! access as of that moment. A checked write holds the gate exclusively from
//! its check to its admission, and a write that can change ancestry holds it
//! shared, so no check reads ancestry a concurrent write is changing, in
//! root or in any partition.

use std::{cell::RefCell, marker::PhantomData, sync::Arc};

use myko_auth::{Access, AuthSession, Content, EntityAction, RowDenied, RowSide};

use super::ProposedState;
use crate::{
    core::item::AnyItem,
    relationship::{AccessTree, FkExtractor, RowLookup, row_allows_under},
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
        None => {
            let row = proposed
                .upserts
                .iter()
                .chain(proposed.deletes)
                .find(protected)
                .map_or_else(
                    || ("mutation", Arc::from("")),
                    |row| (row.entity_type(), row.id()),
                );
            return Err(WriteDenied {
                denied: RowDenied {
                    entity_type: row.0,
                    id: row.1,
                    action: EntityAction::Write,
                    side: RowSide::Stored,
                },
                concealed: false,
            });
        }
    };
    let Some(access) = session.access() else {
        return Ok(());
    };
    let stored_rows = proposed.registry.as_ref();
    let stored_row = |row: &Arc<dyn AnyItem>| {
        admitted.map_or_else(
            || stored_rows.row(row.entity_type(), &row.id()),
            |admitted| admitted(row),
        )
    };
    for row in proposed.upserts.iter().filter(protected) {
        let destination = tree.content_of(row.as_ref(), proposed);
        if let Some(stored) = stored_row(row) {
            let content = tree.content_of(stored.as_ref(), stored_rows);
            check(
                &access,
                EntityAction::Write,
                &stored,
                &content,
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
            &destination,
            RowSide::Destination,
        )?;
    }
    for row in proposed.deletes.iter().filter(protected) {
        let stored = stored_row(row).unwrap_or_else(|| row.clone());
        let content = tree.content_of(stored.as_ref(), stored_rows);
        check(
            &access,
            EntityAction::Delete,
            &stored,
            &content,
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

/// Ancestry resolved against the write's final state, so a parent or join
/// created in the same write counts.
impl RowLookup for ProposedState<'_> {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        self.get(entity_type, &Arc::from(id))
    }

    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>> {
        self.items(entity_type)
            .into_iter()
            .filter(|join| fk(join.as_any()).is_some_and(|key| &*key == id))
            .collect()
    }
}
