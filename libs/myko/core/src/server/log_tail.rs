//! Following a persisted log that this host shares with others.

use super::{LogLoad, MykoServerContext};
use crate::wire::MEvent;

/// Where a row is in its log. Ids order all rows of the log, those of one
/// item as the log orders them, and a row written after another was read has
/// the higher one. They need not be dense.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogId(pub u64);

/// A committed row of the log.
#[derive(Clone, Debug)]
pub struct LogRow {
    pub id: LogId,
    pub event: MEvent,
}

/// One reader of a log that numbers its rows, for a backend whose host reads
/// its own rows back ([`Persister::tails_own_rows`](super::Persister::tails_own_rows)).
///
/// Hosts that read each other's rows end on the log's last row for each item,
/// whatever order the rows are read in: a row counts only if its id is above
/// the highest read for its item. Another host's row that counts is applied at
/// once. This host's own row that counts is compared with the store once no
/// write of the item is on its way, and applied if the store holds something
/// else.
///
/// A host that has seen no other host's row, read or in a snapshot, applies
/// nothing, so it can stay on another row than its log's last. A host
/// restarted under a new id takes the rows of its earlier run for another
/// host's. A partitioned server never applies its own rows again, but counts
/// their ids: an older row of another host that commits late does not replace
/// them.
///
/// While it lives, the context tracks the writes whose rows it will read.
/// Dropping it ends that, so a reader that stops costs no memory. Create it
/// before the host writes what the snapshot should settle: a snapshot hands
/// over the delete of an item only if the host wrote the item while a
/// `LogTail` lived.
pub struct LogTail {
    ctx: MykoServerContext,
}

impl LogTail {
    pub(super) fn new(ctx: &MykoServerContext) -> Self {
        ctx.own_rows.follow();
        Self { ctx: ctx.clone() }
    }

    /// Start loading a snapshot of the log, which [`read`](Self::read) then
    /// continues from. `oldest_unread` is the lowest id below the snapshot
    /// that the reader may still hand in, if any: it hands in none below it
    /// later. A snapshot with such an id also pushes
    /// the latest row of each item above it that is a delete, so that a row
    /// committing late does not bring the item back. See also
    /// [`LogLoad::written`] and [`LogLoad::sent`]: a backend must hand in
    /// what both ask for.
    pub fn load(&mut self, oldest_unread: Option<LogId>) -> LogLoad {
        let (written, sent) = self.ctx.own_rows.loading(oldest_unread);
        LogLoad::new(&self.ctx, written, sent)
    }

    /// Take rows read from the log, each once, in the order of their ids. Rows
    /// that share a transaction id follow each other and are applied together.
    ///
    /// `oldest_unread` is the lowest id the reader has passed over and may
    /// still hand in, when a row can commit after one with a higher id. A
    /// reader never hands in a row below one it has read unless it named an
    /// id at or below it here before.
    ///
    /// Call it between reads too, with no rows: a row kept back while a write
    /// of its item ran is applied then.
    pub fn read(&mut self, rows: &[LogRow], oldest_unread: Option<LogId>) {
        let rows: Vec<_> = rows.iter().map(|row| (row.id, &row.event)).collect();
        self.ctx.read_logged(&rows, oldest_unread);
    }
}

impl Drop for LogTail {
    fn drop(&mut self) {
        self.ctx.own_rows.unfollow();
    }
}
