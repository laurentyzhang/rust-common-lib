//! Conflict reports and the diagnostics verdicts are selected from.

use super::{AccessConflict, Reason};
use crate::orchestrator::scheduler::ID;

/// Groups access conflicts for a single transaction.
#[derive(Clone)]
pub struct TransactionConflictReport {
    pub tx_id: u64,
    pub access_conflicts: Vec<AccessConflict>,
}

/// Affected job, related peers, and keyed reason used for selection and reporting.
#[derive(Clone)]
pub struct Diagnostic<K> {
    pub id: ID,
    pub peers: Vec<ID>,
    pub reason: Reason<K>,
}
