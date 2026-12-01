//! Why a job is rejected: access conflicts, numeric errors, gas, or a rejected dependency.

use crate::crdt;
use crate::orchestrator::scheduler::ID;

/// Incompatible accesses to the same key, with diagnostic details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessConflict {
    CreationConflict(String),
    ExistenceConflict(String),
    ReadConflict(String),
    DeltaConflict(String),
    RemoveConflict(String),
}

/// Describes an access conflict, numeric constraint failure, or rejected dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason<K = ()> {
    GasLimitExceeded,
    NumericError(K, crdt::Error),
    AccessConflict(K, AccessConflict),
    /// A rejected job that this job depends on.
    Dependency(ID),
    None,
}
