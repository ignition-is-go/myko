//! The ways a message can take on one connection.

/// A way of its own on a connection.
///
/// What goes on one arrives in the order in which it was sent. What goes on
/// two has no order between them. So nothing on one waits for what is on
/// another, and nothing may rely on having come after it.
///
/// A driver sends [`Channel::First`] before all others, and the others in
/// turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Channel {
    /// What must not wait: the frames of the connection itself, votes,
    /// sessions and removals. It should carry only what is short.
    First,
    /// Values that are never stored, and every kind of the program's own that
    /// [`crate::Options::channels`] does not name.
    Live,
    /// News, the asks of walks, and their answers when they are short.
    Walk,
    /// The long answers of walks.
    Bulk,
}

impl Channel {
    pub const ALL: [Self; 4] = [Self::First, Self::Live, Self::Walk, Self::Bulk];

    /// What stands for it in a byte.
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::First => 0,
            Self::Live => 1,
            Self::Walk => 2,
            Self::Bulk => 3,
        }
    }

    /// `None` when no channel has this number.
    #[must_use]
    pub fn of_number(number: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|one| one.number() == number)
    }

    /// Whose turn it is, when several channels of one connection have
    /// something. `First` goes first, and not twice in a row while another
    /// waits. The others take turns after `last`, which had the last turn
    /// among them.
    #[must_use]
    pub fn next(
        was_first: bool,
        last: Option<Self>,
        has_some: impl Fn(Self) -> bool,
    ) -> Option<Self> {
        let others = || {
            Self::ALL
                .into_iter()
                .filter(|one| *one != Self::First && has_some(*one))
        };
        let other = others()
            .find(|one| Some(*one) > last)
            .or_else(|| others().next());
        if has_some(Self::First) && (!was_first || other.is_none()) {
            Some(Self::First)
        } else {
            other
        }
    }
}

/// One of something for each channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Each<T> {
    pub first: T,
    pub live: T,
    pub walk: T,
    pub bulk: T,
}

impl<T> Each<T> {
    /// Makes one for each.
    pub fn make(mut one: impl FnMut(Channel) -> T) -> Self {
        Self {
            first: one(Channel::First),
            live: one(Channel::Live),
            walk: one(Channel::Walk),
            bulk: one(Channel::Bulk),
        }
    }

    pub const fn of(&self, channel: Channel) -> &T {
        match channel {
            Channel::First => &self.first,
            Channel::Live => &self.live,
            Channel::Walk => &self.walk,
            Channel::Bulk => &self.bulk,
        }
    }

    pub const fn of_mut(&mut self, channel: Channel) -> &mut T {
        match channel {
            Channel::First => &mut self.first,
            Channel::Live => &mut self.live,
            Channel::Walk => &mut self.walk,
            Channel::Bulk => &mut self.bulk,
        }
    }
}
