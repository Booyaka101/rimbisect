use std::fmt;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A problem the user can fix; printed without a traceback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserError(pub String);

impl UserError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UserError {}

/// The game or mod list changed, so recorded trials no longer answer for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleRun(pub String);

impl fmt::Display for StaleRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StaleRun {}

/// The search cannot continue: repeated unresolved trial, or narrowed culprits do not reproduce alone.
#[derive(Debug, Clone)]
pub struct Inconclusive {
    pub message: String,
    pub advice: String,
    pub trial_number: Option<usize>,
}

impl fmt::Display for Inconclusive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Inconclusive {}

#[derive(Debug)]
pub enum RunError {
    User(UserError),
    Stale(StaleRun),
    Inconclusive(Inconclusive),
    Interrupted,
}

impl From<UserError> for RunError {
    fn from(err: UserError) -> Self {
        Self::User(err)
    }
}

impl From<StaleRun> for RunError {
    fn from(err: StaleRun) -> Self {
        Self::Stale(err)
    }
}

impl From<Inconclusive> for RunError {
    fn from(err: Inconclusive) -> Self {
        Self::Inconclusive(err)
    }
}
