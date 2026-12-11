//! `Expansion`, what adds records to a batch before the per-key checks; any type may have one.

use crate::crdt::state::{Status, Tracked};
use crate::execution::output::ExecutionOutput;
use crate::store::key::Key;

/// Adds the records a batch's records imply, for the per-key checks to find their conflicts.
pub trait Expansion {
    /// Notes one of the batch's records.
    fn import(&mut self, record: &ExecutionOutput<Key, Tracked<Status, Status>>);

    /// Returns the records to add to the batch, and starts a new batch.
    fn expand(&mut self) -> Vec<ExecutionOutput<Key, Tracked<Status, Status>>>;
}
