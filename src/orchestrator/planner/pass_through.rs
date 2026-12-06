//! The pass-through planner, for the multiprocessor's jobs: every job, deposits included, in its
//! own sequence in one generation, with the joiners in a second one.

use super::{Greedy, Plan};
use crate::execution::workload::{Block, Generation, Job, JobSequence, TransactionGasLimit};
use crate::orchestrator::meta::CalleeId;
use crate::orchestrator::{resolver::ConflictDetector, scheduler};
use crate::store::key::Key;
use alloy_evm::{
    block::BlockExecutionError,
    revm::{Database, state::EvmState},
};
use std::collections::BTreeMap;

use crate::orchestrator::resolver::CommitVerdict;
use crate::orchestrator::scheduler::Scheduler;

/// Plans every job, deposits included, into its own sequence in one generation; each joinable
/// function's last job joins its calls, in place when it is the only one, otherwise as a sequence
/// of its own in a second generation. It loads the callees' metadata through the block's planner,
/// so conflicts between the jobs are learned as a block's are.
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
    /// Loads the callees' metadata, then places each job in its own sequence in one generation,
    /// moving the joiners of functions called more than once into a second generation.
    fn plan<Tx: TransactionGasLimit>(
        &mut self,
        jobs: impl IntoIterator<Item = Job<Tx>>,
    ) -> Result<Block<Tx>, BlockExecutionError> {
        let mut jobs = self.planner.prepare(jobs)?;
        // Each joinable function's calls; its last one joins the others.
        let mut calls = BTreeMap::<CalleeId, Vec<usize>>::new();
        for (index, job) in jobs.iter().enumerate() {
            if job.meta.trigger_prepaid_gas > 0 {
                calls.entry(job.meta.id).or_default().push(index);
            }
        }
        let mut joiners = Vec::new();
        for calls in calls.values() {
            let (&last, triggers) = calls.split_last().expect("a function is called");
            jobs[last].meta.in_join_phase = true;
            if !triggers.is_empty() {
                let triggers = triggers
                    .iter()
                    .map(|&index| jobs[index].id.global)
                    .collect();
                joiners.push((last, triggers));
            }
        }
        // Remove from the back so earlier indexes stay valid, then restore the job order.
        joiners.sort_unstable_by_key(|(index, _)| std::cmp::Reverse(*index));
        let mut joined = Vec::with_capacity(joiners.len());
        let mut triggers = BTreeMap::new();
        for (index, indexes) in joiners {
            let joiner = jobs.remove(index);
            triggers.insert(joiner.id.global, indexes);
            joined.push(JobSequence::new(vec![joiner]));
        }
        joined.reverse();

        let mut generations = scheduler::PassThrough.schedule(jobs);
        if !joined.is_empty() {
            let mut generation = Generation::new(joined);
            generation.triggers = triggers;
            generation.assign_ids(1);
            generations.push(generation);
        }
        Ok(Block { generations })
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
