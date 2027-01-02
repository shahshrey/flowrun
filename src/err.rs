//! One error type whose variants the CLI maps to exit codes.
use std::fmt;

#[derive(Debug, Clone)]
pub enum Error {
    /// Flow load/validation error -> "flow error: ..." exit 2
    Flow(String),
    /// LockHeld -> "run is busy: ..." exit 4
    LockHeld(String),
    /// ProviderPolicyError -> "provider refused: ..." exit 2
    Policy(String),
    /// FileExistsError -> exit 2
    Exists(String),
    /// RunNotReady -> exit 2
    NotReady(String),
    /// ContainmentError: the child never ran
    #[allow(dead_code)]
    Containment(String),
    /// The program of an agent, command or check was not found -> exit 2
    Missing(String),
    /// flowrun.toml problem -> "config error: ..." exit 2
    Config(String),
    /// anything else: I/O, SQLite and value errors
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Flow(m) | Error::LockHeld(m) | Error::Policy(m) | Error::Exists(m) | Error::NotReady(m)
            | Error::Containment(m) | Error::Missing(m) | Error::Config(m) | Error::Other(m) => f.write_str(m),
        }
    }
}

impl From<crate::sqlite::SqlError> for Error {
    fn from(e: crate::sqlite::SqlError) -> Error {
        Error::Other(e.msg)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Other(e.to_string())
    }
}

pub type R<T> = Result<T, Error>;
