use crate::common::codec;
use crate::crdt;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    State(crdt::Error),
    Transition(String),
    SetNoneToValue,
    DeleteNonexistingEntry,
    ValueCannotBeRecreated,
    ValueCannotBeStripped,
    NotFound,
    EntryNotFound,
    Database(String),
    Codec(String),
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
