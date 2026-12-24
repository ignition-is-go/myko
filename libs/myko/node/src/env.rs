use myko_entry::WallTime;

/// The node's wall clock. A test supplies one it moves by hand.
pub trait Clock {
    fn now(&self) -> WallTime;
}

/// The node's source of random bytes, for salts and for the name of each start.
///
/// It must not give the same bytes after the journal is opened again. A start
/// that takes the name of an earlier one counts its signatures from 1 again,
/// and the node then takes its own for ones it forgot.
pub trait Entropy {
    fn fill(&mut self, bytes: &mut [u8]);
}

/// What a node takes from its surroundings. Nothing in the node reads a
/// clock or a random source any other way.
pub struct Env {
    pub clock: Box<dyn Clock>,
    pub entropy: Box<dyn Entropy>,
}
