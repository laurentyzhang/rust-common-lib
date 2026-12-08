use crate::common::codec;
use crate::crdt;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    State(crdt::Error),
    Transition(String),
    SetNoneToValue,
    ValueCannotBeRecreated,
    Database(String),
    Codec(String),
}

/// Builds errors from the failures of the stores underneath.
impl Error {
    /// Reports a store failure as a database error.
    pub fn database<E: std::fmt::Debug>(error: E) -> Self {
        Self::Database(format!("{error:?}"))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transition(message) => f.write_str(message),
            _ => write!(f, "{self:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl alloy_evm::revm::database_interface::DBErrorMarker for Error {}

impl From<codec::Error> for Error {
    /// Reports a slot codec failure as a store codec error.
    fn from(error: codec::Error) -> Self {
        Self::Codec(error.to_string())
    }
}

impl From<crdt::Error> for Error {
    fn from(error: crdt::Error) -> Self {
        Self::State(error)
    }
}
