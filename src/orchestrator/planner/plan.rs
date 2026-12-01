//! `Plan`, what `Block::run` takes as its planner.

use crate::execution::workload::{Block, TransactionGasLimit};
use crate::orchestrator::resolver::{CommitVerdict, ConflictDetector};
use crate::orchestrator::scheduler::Job;
use crate::store::key::Key;
use alloy_evm::{block::BlockExecutionError, revm::state::EvmState};

/// Plans jobs into generations, holds the checker they run with, and learns from their conflicts;
/// `Block::run` takes any planner.
pub trait Plan {
    /// Schedules `jobs` into generations.
    fn plan<Tx: TransactionGasLimit>(
        &mut self,
        jobs: impl IntoIterator<Item = Job<Tx>>,
    ) -> Result<Block<Tx>, BlockExecutionError>;

    /// Returns the checker the generations run with.
    fn checker(&mut self) -> &mut ConflictDetector;

    /// Converts verdict conflicts into metadata changes for the caller to commit.
    fn build_conflict_meta_updates<'a>(
        &mut self,
        verdicts: impl IntoIterator<Item = &'a CommitVerdict<Key>>,
        current: &EvmState,
    ) -> Result<EvmState, BlockExecutionError>;
}
