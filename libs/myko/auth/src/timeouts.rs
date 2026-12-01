use std::time::Duration;

/// Time limits for requests to an authorization server.
///
/// Apps choose these values, typically from their own configuration.
/// `Duration::ZERO` disables a limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timeouts {
    /// Limit for each HTTP request to the authorization server.
    pub http: Duration,
    /// Limit for a whole interactive sign-in, from start until the user finishes.
    pub interactive: Duration,
}

impl Default for Timeouts {
    /// 30 seconds per request and 3 minutes per interactive sign-in.
    fn default() -> Self {
        Self {
            http: Duration::from_secs(30),
            interactive: Duration::from_mins(3),
        }
    }
}

impl Timeouts {
    /// Both limits disabled.
    pub const NONE: Self = Self {
        http: Duration::ZERO,
        interactive: Duration::ZERO,
    };
}
