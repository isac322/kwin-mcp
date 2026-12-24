//! The engine's error type. `Display` is exactly the text a client sees.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The caller's arguments are wrong; nothing was done.
    Invalid(String),
    /// The operation failed.
    Runtime(String),
    /// A file of ours could not be written, which no other way to do the operation changes.
    Unwritable(String),
    /// The process is shutting down and cut a wait short.
    Aborted(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Invalid(message)
        | Self::Runtime(message)
        | Self::Unwritable(message)
        | Self::Aborted(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Runtime(error.to_string())
    }
}
