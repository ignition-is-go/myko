//! How much of its runs a peer is given ahead of what it took.

use std::collections::VecDeque;

/// One reply of a run that the peer did not say it took.
struct Given {
    ask: u64,
    bytes: usize,
    at: u64,
    /// Whether nothing else was on its way when it was given.
    is_alone: bool,
}

/// A source that gives all that the line takes fills whatever queue there is
/// on the line, and what must not wait then waits in that queue. So this looks
/// at how long the line takes there and back when the peer took a reply. As
/// long as that is not much more than with one alone, more may be on its way.
///
/// The driver says how long the line takes. Of one that does not know, the
/// time until the peer took the reply is all there is, and a peer with a slow
/// disk then looks like a slow line.
#[derive(Default)]
pub(super) struct Pace {
    given: VecDeque<Given>,
    /// The bytes of those.
    on_way: usize,
    /// How long the line takes there and back now, as the driver knows it.
    line: Option<u64>,
    /// How long it takes when nothing is before a reply.
    alone: Option<u64>,
    /// How many bytes may be on their way.
    room: usize,
    /// When the room was last made smaller.
    cut: Option<u64>,
}

impl Pace {
    /// Whether one more reply of `next` bytes may go. One always may when none is
    /// on its way.
    ///
    /// NOTE(ts): never more than `whole`, the longest message that the peer
    /// takes. One that says that it is enough takes no more than this after it.
    pub(super) fn has_room(&self, most: u64, next: usize, whole: usize) -> bool {
        self.given.is_empty()
            || self.on_way.saturating_add(next) <= whole
                && (most == u64::MAX || self.on_way < self.room)
    }

    /// How long the next reply is for a peer that wishes for so much, where
    /// `usual` is what this node gives otherwise. On a slow line a reply is what
    /// all else waits for, so there must be room for two of them, and else it
    /// is half as long as usual. With room for one, a long one that is alone
    /// would make room for a longer one.
    pub(super) fn length(&self, wish: usize, usual: usize, most: u64) -> usize {
        if most == u64::MAX {
            return wish;
        }
        let half = |bytes: usize| bytes.checked_div(2).unwrap_or(0);
        wish.min(half(self.room).max(half(usual)))
    }

    /// Notes a reply that goes. Without any limit there is nothing to note, and
    /// a peer that says nothing of what it took would have the list grow.
    pub(super) fn gives(&mut self, ask: u64, bytes: usize, now: u64, most: u64, whole: usize) {
        if most == u64::MAX && whole == usize::MAX {
            return;
        }
        self.on_way = self.on_way.saturating_add(bytes);
        self.given.push_back(Given {
            ask,
            bytes,
            at: now,
            is_alone: self.given.is_empty(),
        });
    }

    pub(super) const fn takes(&mut self, line: u64) {
        self.line = Some(line);
    }

    /// The peer took the oldest reply of a run. It may take `most` longer than
    /// one alone.
    pub(super) fn took(&mut self, ask: u64, now: u64, most: u64) {
        let on_way = self.on_way;
        let place = self.given.iter().position(|one| one.ask == ask);
        let Some(one) = place.and_then(|place| self.given.remove(place)) else {
            return;
        };
        self.on_way = on_way.saturating_sub(one.bytes);
        if most == u64::MAX {
            return;
        }
        let took = self.line.unwrap_or_else(|| now.saturating_sub(one.at));
        let alone = match self.alone {
            // NOTE(ts): others may have gone after one that was given alone,
            // and the line then has a queue. That is no measure to start from.
            Some(alone) if !one.is_alone || !self.given.is_empty() => alone.min(took),
            _ => took,
        };
        self.alone = Some(alone);
        let may = alone.saturating_add(most);
        if took <= may {
            // NOTE(ts): only when it was the room that held it up. Else the
            // room would grow while something else is the limit.
            if on_way.saturating_add(one.bytes) >= self.room {
                // Quickly until it was too much once. Then one reply more for
                // each room full of them.
                let more = match self.cut {
                    None => one.bytes,
                    Some(_) => one
                        .bytes
                        .saturating_mul(one.bytes)
                        .checked_div(self.room)
                        .map_or(one.bytes, |more| more.min(one.bytes)),
                };
                self.room = self.room.saturating_add(more);
            }
        } else if self.cut.is_none_or(|cut| one.at >= cut) {
            // NOTE(ts): what was given before the last cut says nothing of the
            // room there is now.
            let part = u128::try_from(self.room)
                .unwrap_or(u128::MAX)
                .saturating_mul(u128::from(may))
                .checked_div(u128::from(took));
            let part = part.and_then(|part| usize::try_from(part).ok());
            let half = self.room.checked_div(2).unwrap_or(0);
            self.room = part.unwrap_or(0).max(half);
            self.cut = Some(now);
        }
    }

    /// The peer says nothing more of this run.
    pub(super) fn ends(&mut self, ask: u64) {
        self.given.retain(|one| one.ask != ask);
        let bytes = self.given.iter().map(|one| one.bytes);
        self.on_way = bytes.fold(0, usize::saturating_add);
    }

    /// What was on its way does not come, so nobody will say that it was taken.
    pub(super) fn forget(&mut self) {
        self.given.clear();
        self.on_way = 0;
    }
}

/// How long this node's own disk takes for a round with a reply of a run.
#[derive(Default)]
pub(super) struct Disk {
    millis: u64,
    is_run: bool,
}

impl Disk {
    pub(super) const fn runs(&mut self) {
        self.is_run = true;
    }

    /// One slow round says little, so each counts for a fourth.
    pub(super) fn took(&mut self, millis: u64) {
        if std::mem::take(&mut self.is_run) {
            let all = self.millis.saturating_mul(3).saturating_add(millis);
            self.millis = all.div_ceil(4);
        }
    }

    /// How long the replies should be.
    pub(super) fn wish(&self, reply: usize, slow: u64, most: usize) -> usize {
        let more = self.millis.checked_div(slow).unwrap_or(0);
        let more = usize::try_from(more).unwrap_or(usize::MAX);
        let wish = reply.saturating_mul(more.saturating_add(1));
        wish.min(most.max(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::{Disk, Pace};

    const REPLY: usize = 80_000;
    const WHOLE: usize = usize::MAX;

    /// Gives a peer replies for so long over a line with this lag there and
    /// back, and this many bytes in a millisecond. Answers the bytes for each
    /// millisecond, and the longest that a reply waited in the line's queue
    /// in the second half.
    fn line(lag: u64, rate: u64, most: u64, millis: u64) -> (u64, u64) {
        let (rate, longest, _) = line_with(REPLY, (lag, rate), most, millis);
        (rate, longest)
    }

    /// The same for a peer that wishes for replies of this length. Answers the
    /// longest one that it was given too.
    fn line_with(
        wish: usize,
        (lag, rate): (u64, u64),
        most: u64,
        millis: u64,
    ) -> (u64, u64, usize) {
        let mut pace = Pace::default();
        let mut size = REPLY;
        let mut long = 0;
        let mut free = 0;
        let mut back = std::collections::VecDeque::new();
        let (mut all, mut longest) = (0_u64, 0);
        for now in 0..millis {
            while let Some((_, bytes)) = back.pop_front_if(|(at, _)| *at <= now) {
                pace.took(1, now, most);
                size = pace.length(wish, REPLY, most);
                all = all.saturating_add(bytes);
            }
            while pace.has_room(most, REPLY, WHOLE) {
                pace.gives(1, size, now, most, WHOLE);
                long = long.max(size);
                let bytes = u64::try_from(size).unwrap_or(0);
                let starts = now.max(free);
                if now > millis.div_euclid(2) {
                    longest = longest.max(starts.saturating_sub(now));
                }
                free = starts.saturating_add(bytes.div_euclid(rate));
                back.push_back((free.saturating_add(lag), bytes));
                // One that never waits fails here and not for want of memory.
                assert!(back.len() < 10_000, "it never waits");
            }
        }
        (all.div_euclid(millis), longest, long)
    }

    #[test]
    fn a_slow_line_is_full_and_its_queue_is_short() {
        let (rate, waits) = line(2, 1000, 50, 60_000);
        assert!(rate >= 950, "{rate} bytes in a millisecond");
        assert!(waits <= 160, "a reply waited {waits} ms");
    }

    #[test]
    fn only_a_line_with_room_is_given_long_replies() {
        let wish = REPLY.saturating_mul(4);
        for (rate, longest) in [(1000, REPLY), (100_000, wish)] {
            let (_, _, long) = line_with(wish, (2, rate), 10, 60_000);
            assert!(long <= longest, "{long} at {rate}");
            assert!(rate < 100_000 || long == wish, "{long} at {rate}");
        }
    }

    #[test]
    fn a_long_line_is_filled() {
        for lag in [100, 400] {
            let (rate, waits) = line(lag, 5000, 50, 120_000);
            assert!(rate >= 4000, "{rate} bytes in a millisecond, lag {lag}");
            assert!(waits <= 160, "a reply waited {waits} ms, lag {lag}");
        }
    }

    #[test]
    fn without_a_limit_nothing_is_noted() {
        let mut pace = Pace::default();
        for _ in 0..100 {
            assert!(pace.has_room(u64::MAX, REPLY, WHOLE));
            pace.gives(1, REPLY, 0, u64::MAX, WHOLE);
        }
        assert!(pace.given.is_empty());
    }

    /// Whatever the line takes, and also when nobody asks how long it takes.
    #[test]
    fn no_more_is_on_its_way_than_the_peer_takes_in_one_message() {
        for most in [0, 50, u64::MAX] {
            let mut pace = Pace::default();
            for now in 0..1000 {
                let mut count = 0_usize;
                while pace.has_room(most, REPLY, REPLY * 5 + 1) {
                    pace.gives(1, REPLY, now, most, REPLY * 5 + 1);
                    count = count.saturating_add(1);
                    assert!(count <= 5, "{count} of them");
                }
                assert!(most == 0 || now < 100 || count > 0);
                pace.took(1, now, most);
            }
        }
    }

    #[test]
    fn a_peer_that_says_nothing_is_given_one_reply() {
        let mut pace = Pace::default();
        assert!(pace.has_room(50, REPLY, WHOLE));
        pace.gives(1, REPLY, 0, 50, WHOLE);
        assert!(!pace.has_room(50, REPLY, WHOLE));
        // Nor is it for one that nobody gave.
        pace.took(2, 5, 50);
        assert!(!pace.has_room(50, REPLY, WHOLE));
        pace.ends(2);
        assert!(!pace.has_room(50, REPLY, WHOLE));
        pace.ends(1);
        assert!(pace.has_room(50, REPLY, WHOLE));
        pace.gives(1, REPLY, 0, 50, WHOLE);
        pace.forget();
        assert!(pace.has_room(50, REPLY, WHOLE));
    }

    #[test]
    fn a_slow_disk_wishes_for_long_replies() {
        let mut disk = Disk::default();
        let wish = |disk: &Disk| disk.wish(100, 20, 400);
        assert_eq!(wish(&disk), 100);
        for (millis, size) in [(10, 100), (45, 300), (500, 400), (0, 100)] {
            for _ in 0..40 {
                disk.runs();
                disk.took(millis);
            }
            assert_eq!(wish(&disk), size, "{millis} ms");
        }
        // Rounds without a reply say nothing.
        disk.took(1000);
        assert_eq!(wish(&disk), 100);
        disk.runs();
        disk.took(1000);
        assert_eq!(disk.wish(100, 20, 50), 100);
        assert_eq!(disk.wish(100, u64::MAX, 400), 100);
    }

    /// The peer's disk is slow, and the line is not.
    #[test]
    fn a_slow_disk_is_no_slow_line() {
        let (mut pace, mut now, mut most) = (Pace::default(), 0, 0);
        for round in 0..40_u64 {
            pace.takes(5);
            let mut count = 0_u64;
            while count < 32 && pace.has_room(50, REPLY, WHOLE) {
                pace.gives(1, REPLY, now, 50, WHOLE);
                count = count.saturating_add(1);
            }
            now = now
                .saturating_add(20)
                .saturating_add(round.saturating_mul(100));
            for _ in 0..count {
                pace.took(1, now, 50);
            }
            most = count;
        }
        assert_eq!(most, 32);
        // Now it is the line.
        pace.gives(1, REPLY, now, 50, WHOLE);
        pace.gives(1, REPLY, now, 50, WHOLE);
        pace.takes(500);
        let before = pace.room;
        pace.took(1, now, 50);
        assert!(pace.room < before);
    }

    /// The peer's disk stood still once. The line has as much room as before.
    #[test]
    fn one_long_wait_does_not_last() {
        let mut pace = Pace::default();
        let mut now = 0;
        for round in 0..40 {
            let mut count = 0_u64;
            while pace.has_room(50, REPLY, WHOLE) {
                pace.gives(1, REPLY, now, 50, WHOLE);
                count = count.saturating_add(1);
                if count == 8 {
                    break;
                }
            }
            if round > 30 {
                assert_eq!(count, 8);
            }
            now = now.saturating_add(if round == 20 { 2000 } else { 100 });
            for _ in 0..count {
                pace.took(1, now, 50);
            }
        }
    }
}
