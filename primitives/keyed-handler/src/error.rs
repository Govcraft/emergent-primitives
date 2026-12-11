//! Separate bad input from a broken store or IPC connection.
use std::{error::Error, fmt};

/// Invalid input can be routed to an error topic. Persistence, decoding and
/// delivery failures must stop processing so the supervisor can recover.
#[derive(Debug)]
#[non_exhaustive]
pub enum HandlerError {
    /// Invalid configuration or payload.
    Invalid(String),
    /// A stored transition could not be decoded or encoded.
    State(serde_json::Error),
    /// State database failure.
    Database(rusqlite::Error),
    /// Filesystem or process signal failure.
    Io(std::io::Error),
    /// Engine connection or publication failure.
    Client(emergent_client::ClientError),
    /// Actor or clock failure.
    Runtime(String),
}

impl fmt::Display for HandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Runtime(message) => f.write_str(message),
            Self::State(error) => write!(f, "invalid persisted state: {error}"),
            Self::Database(error) => write!(f, "state database: {error}"),
            Self::Io(error) => error.fmt(f),
            Self::Client(error) => error.fmt(f),
        }
    }
}

impl Error for HandlerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::State(error) => Some(error),
            Self::Database(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Client(error) => Some(error),
            Self::Invalid(_) | Self::Runtime(_) => None,
        }
    }
}

impl From<serde_json::Error> for HandlerError {
    fn from(error: serde_json::Error) -> Self {
        Self::State(error)
    }
}
impl From<rusqlite::Error> for HandlerError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}
impl From<std::io::Error> for HandlerError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<emergent_client::ClientError> for HandlerError {
    fn from(error: emergent_client::ClientError) -> Self {
        Self::Client(error)
    }
}
impl From<emergent_client::types::InvalidMessageType> for HandlerError {
    fn from(error: emergent_client::types::InvalidMessageType) -> Self {
        Self::Invalid(error.to_string())
    }
}
impl From<String> for HandlerError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}
impl From<&str> for HandlerError {
    fn from(message: &str) -> Self {
        Self::Invalid(message.to_owned())
    }
}
