//! Log ids the tail has passed without seeing their row.
//!
//! Ids come from a sequence, but a row becomes visible only when its writer's
//! transaction commits. A transaction that took id 11 and commits after one
//! holding id 13 leaves 11 absent when the tail reads 13, and a reader that
//! only ever looks above its high-water mark never sees it. Each such id is
//! kept here and looked up again until its row appears or [`GAP_TTL`] passes.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// How long a transaction may stay uncommitted behind a later id before its row
/// is given up on. Producer batches commit within milliseconds; the margin is for
/// slow writers sharing the table. An id still absent after this is a rolled-back
/// transaction or a skipped sequence value.
pub(super) const GAP_TTL: Duration = Duration::from_secs(60);

/// Bounds the memory and the per-poll lookup when a large sparse range (a pruned
/// table, a sequence that jumped) would otherwise register as missing rows.
const MAX_OPEN_GAPS: usize = 20_000;

/// How far below the snapshot's high-water mark startup looks for in-flight rows.
pub(super) const SNAPSHOT_GAP_WINDOW: i64 = 20_000;

#[derive(Debug, Default)]
pub(super) struct TailGaps {
    open: BTreeMap<i64, Instant>,
}

impl TailGaps {
    /// Registers `from..=to` as ids whose rows have not been seen. Returns how
    /// many ids were dropped because the tracker is full.
    pub(super) fn open_range(&mut self, from: i64, to: i64, now: Instant) -> usize {
        let mut id = from;
        while id <= to {
            if self.open.len() >= MAX_OPEN_GAPS {
                return usize::try_from(to.saturating_sub(id).saturating_add(1))
                    .unwrap_or(usize::MAX);
            }
            self.open.entry(id).or_insert(now);
            id = id.saturating_add(1);
        }
        0
    }

    pub(super) fn close(&mut self, id: i64) {
        self.open.remove(&id);
    }

    /// Drops ids that stayed absent for `ttl`; returns how many.
    pub(super) fn expire(&mut self, now: Instant, ttl: Duration) -> usize {
        let before = self.open.len();
        self.open
            .retain(|_, since| now.saturating_duration_since(*since) < ttl);
        before.saturating_sub(self.open.len())
    }

    pub(super) fn ids(&self) -> Vec<i64> {
        self.open.keys().copied().collect()
    }

    /// The lowest id still absent.
    pub(super) fn first(&self) -> Option<i64> {
        self.open.keys().next().copied()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.open.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skipped_id_stays_open_until_its_row_arrives() {
        let now = Instant::now();
        let mut gaps = TailGaps::default();
        // The tail read 10, then 13: ids 11 and 12 committed behind it.
        gaps.open_range(11, 12, now);
        assert_eq!(gaps.ids(), vec![11, 12]);
        gaps.close(11);
        assert_eq!(gaps.ids(), vec![12]);
        gaps.close(12);
        assert!(gaps.is_empty());
    }

    #[test]
    fn an_id_that_never_commits_is_given_up_after_the_ttl() {
        let start = Instant::now();
        let mut gaps = TailGaps::default();
        gaps.open_range(5, 5, start);
        gaps.open_range(9, 9, start + Duration::from_secs(40));
        assert_eq!(gaps.expire(start + Duration::from_secs(59), GAP_TTL), 0);
        assert_eq!(gaps.expire(start + Duration::from_secs(61), GAP_TTL), 1);
        assert_eq!(gaps.ids(), vec![9]);
    }

    #[test]
    fn reopening_an_id_keeps_its_first_sighting() {
        let start = Instant::now();
        let mut gaps = TailGaps::default();
        gaps.open_range(5, 5, start);
        gaps.open_range(5, 5, start + Duration::from_secs(50));
        assert_eq!(gaps.expire(start + Duration::from_secs(61), GAP_TTL), 1);
    }

    #[test]
    fn a_huge_sparse_range_is_bounded() {
        let mut gaps = TailGaps::default();
        let dropped = gaps.open_range(1, 1_000_000, Instant::now());
        assert_eq!(gaps.ids().len(), MAX_OPEN_GAPS);
        assert_eq!(dropped, 1_000_000 - MAX_OPEN_GAPS);
    }
}
