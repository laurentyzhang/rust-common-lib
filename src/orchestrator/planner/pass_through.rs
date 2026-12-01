//! The pass-through planner, for the multiprocessor's jobs: every job, deposits included, in its
//! own sequence in one generation, with no scheduling.

use super::{Greedy, Plan};
use crate::execution::workload::{Block, Job, TransactionGasLimit};
use crate::orchestrator::{resolver::ConflictDetector, scheduler};
use crate::store::key::Key;
use alloy_evm::{
    block::BlockExecutionError,
    revm::{Database, state::EvmState},
};

use crate::orchestrator::resolver::CommitVerdict;
use crate::orchestrator::scheduler::Scheduler;

/// Plans every job, deposits included, into its own sequence in one generation. It loads the
/// callees' metadata through the block's planner, so conflicts between the jobs are learned as a
/// block's are.
pub struct PassThrough<DB: Database> {
    planner: Greedy<DB>,
}

/// Construction over the database the callees' metadata is read from.
impl<DB: Database> PassThrough<DB> {
    /// Creates a pass-through planner reading metadata from `db`.
    pub fn new(db: DB) -> Self {
        Self {
            planner: Greedy::new(db, Default::default()),
        }
    }
}

/// Places each job in its own sequence; checking and learning are the block planner's.
impl<DB: Database> Plan for PassThrough<DB> {
    /// Loads the callees' metadata, then places each job in its own sequence in one generation.
    fn plan<Tx: TransactionGasLimit>(
        &mut self,
        jobs: impl IntoIterator<Item = Job<Tx>>,
    ) -> Result<Block<Tx>, BlockExecutionError> {
        let jobs = self.planner.prepare(jobs)?;
        Ok(Block {
            generations: scheduler::PassThrough.schedule(jobs),
        })
    }

    /// Returns the checker the generation runs with.
    fn checker(&mut self) -> &mut ConflictDetector {
        self.planner.checker()
    }

    /// Converts verdict conflicts into metadata changes, as the block's planner does.
    fn build_conflict_meta_updates<'a>(
        &mut self,
        verdicts: impl IntoIterator<Item = &'a CommitVerdict<Key>>,
        current: &EvmState,
    ) -> Result<EvmState, BlockExecutionError> {
        self.planner.build_conflict_meta_updates(verdicts, current)
    }
}
