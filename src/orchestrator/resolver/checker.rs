//! `Checker`, what a generation's conflict checking runs through.

use super::CommitVerdict;
use crate::crdt::state::{Status, Tracked};
use crate::execution::output::ExecutionOutput;

/// Collects execution records and returns complete per-job verdicts for a generation.
pub trait Checker<K> {
    fn import(&mut self, records: Vec<ExecutionOutput<K, Tracked<Status, Status>>>);
    fn check(&mut self) -> Vec<CommitVerdict<K>>;
}
