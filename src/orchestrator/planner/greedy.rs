//! The block's planner: greedy scheduling over the callees' conflict history.

use std::collections::{BTreeMap, BTreeSet};

use super::Plan;
use crate::execution::set;
use crate::execution::workload::{Block, Generation, JobSequence, TransactionGasLimit};
use crate::orchestrator::meta::{CalleeId, Meta};
use crate::orchestrator::resolver::{CommitVerdict, ConflictDetector, Reason};
use crate::orchestrator::scheduler::{self, CalleeProfile, Job, Scheduler};
use crate::store::key::Key;
use alloy_evm::{
    block::BlockExecutionError,
    revm::{Database, state::EvmState},
};

/// Scheduling and conflict detection state for one generation.
pub struct Greedy<DB: Database> {
    pub db: DB,
    pub scheduler: scheduler::Greedy,
    pub checker: ConflictDetector,
    pub block_gas_limit: u64,
    callees: BTreeMap<u64, Option<CalleeId>>,
    meta_lookup: BTreeSet<Meta>,
}

// The greedy planner manages the scheduling and conflict detection for transactions within a generation.
impl<DB: Database> Greedy<DB> {
    /// Creates a planner with the supplied database and scheduler configuration.
    /// The block executor sets the gas limit before planning a block.
    pub fn new(db: DB, config: scheduler::Config) -> Self {
        Self {
            db,
            scheduler: scheduler::Greedy::with_config(config),
            checker: ConflictDetector::new(vec![Box::new(set::Expansion::new())]),
            block_gas_limit: u64::MAX,
            callees: BTreeMap::new(),
            meta_lookup: BTreeSet::new(),
        }
    }

    /// Loads each callee's metadata into the scheduler's profiles and each job's prepaid join gas,
    /// and records each job's callee for learning from its conflicts; returns the jobs to schedule.
    pub(super) fn prepare<Tx: TransactionGasLimit>(
        &mut self,
        jobs: impl IntoIterator<Item = Job<Tx>>,
    ) -> Result<Vec<Job<Tx>>, BlockExecutionError> {
        let mut jobs = jobs.into_iter().collect::<Vec<_>>();
        let mut callees = BTreeSet::new();
        let mut job_callees = BTreeMap::new();
        for job in &jobs {
            let callee = job
                .contract
                .map(|contract| CalleeId::new(contract, job.meta.id.selector));
            if let Some(callee) = callee {
                callees.insert(callee);
            }
            job_callees.insert(job.id.global, callee);
        }
        let mut meta_lookup = BTreeSet::new();
        for id in callees {
            let meta = match Meta::get_by_id(&meta_lookup, id) {
                Some(meta) => meta,
                None => {
                    let meta = Meta::load(&mut self.db, id.account, id.selector)?;
                    meta_lookup.insert(meta);
                    Meta::get_by_id(&meta_lookup, id).unwrap()
                }
            };
            self.scheduler.set_profile(
                id.compact,
                CalleeProfile {
                    conflict_peers: meta.conflict_peers.clone(),
                    sequential_only: meta.sequential_only,
                    joinable: meta.trigger_prepaid_gas > 0,
                    sequential: meta.sequential,
                },
            );
        }
        // A call to a joinable function is a trigger: it prepays its callee's join gas.
        for job in &mut jobs {
            if let Some(Some(callee)) = job_callees.get(&job.id.global)
                && let Some(meta) = Meta::get_by_id(&meta_lookup, *callee)
            {
                job.meta.trigger_prepaid_gas = meta.trigger_prepaid_gas;
            }
        }
        self.meta_lookup = meta_lookup;

        self.callees = job_callees;
        Ok(jobs)
    }
}

/// The block's planner: greedy scheduling over the callees' conflict history.
impl<DB: Database> Plan for Greedy<DB> {
    /// Schedules deposits before the remaining jobs, then validates the declared block gas, each
    /// job's surcharged. Loads each function's contract meta_lookup before building the plan.
    fn plan<Tx: TransactionGasLimit>(
        &mut self,
        jobs: impl IntoIterator<Item = Job<Tx>>,
    ) -> Result<Block<Tx>, BlockExecutionError> {
        let jobs = self.prepare(jobs)?;
        let (mut deposits, other): (Vec<_>, Vec<_>) =
            jobs.into_iter().partition(|job| job.is_l1_deposit);
        let mut generations = self.scheduler.schedule(other);
        if !deposits.is_empty() {
            deposits.sort_by_key(|job| job.id.global);
            // Deposits aren't scheduled, so a call to a joinable function joins itself.
            for job in &mut deposits {
                job.meta.in_join_phase = true;
            }
            generations.insert(0, Generation::new(vec![JobSequence::new(deposits)]));
            for (index, generation) in generations.iter_mut().enumerate() {
                generation.assign_ids(index as u64);
            }
        }
        let gas: u128 = generations
            .iter()
            .flat_map(|generation| &generation.sequences)
            .flat_map(|sequence| &sequence.jobs)
            .map(|job| u128::from(job.gas_limit()))
            .sum();
        if gas >= u128::from(self.block_gas_limit) {
            return Err(BlockExecutionError::msg(format!(
                "declared transaction gas total {gas} must be below block gas limit {}",
                self.block_gas_limit
            )));
        }
        Ok(Block { generations })
    }

    /// Returns the checker the generations run with.
    fn checker(&mut self) -> &mut ConflictDetector {
        &mut self.checker
    }

    /// Converts verdict conflicts into meta_lookup changes for the caller to commit.
    fn build_conflict_meta_updates<'a>(
        &mut self,
        verdicts: impl IntoIterator<Item = &'a CommitVerdict<Key>>,
        current: &EvmState,
    ) -> Result<EvmState, BlockExecutionError> {
        let mut updates = EvmState::default();
        for verdict in verdicts {
            // Map the verdict's job ID to the callee recorded during planning.
            let left = self.callees.get(&verdict.id.global).ok_or_else(|| {
                BlockExecutionError::msg("conflicting transaction was not scheduled")
            })?;

            // Do pairwise conflict recording for each party involved in the verdict.
            for (right_id, reason) in &verdict.conflicts {
                // Learn only from direct access conflicts between distinct jobs.
                if *right_id == verdict.id || !matches!(reason, Reason::AccessConflict(_, _)) {
                    continue;
                }
                let right = self.callees.get(&right_id.global).ok_or_else(|| {
                    BlockExecutionError::msg("conflicting transaction was not scheduled")
                })?;
                if let (Some(left), Some(right)) = (*left, *right) {
                    let mut left = Meta::take_by_id(&mut self.meta_lookup, left).unwrap();
                    let mut right = if left.id == right {
                        None
                    } else {
                        Some(Meta::take_by_id(&mut self.meta_lookup, right).unwrap())
                    };

                    // Record new conflict peers for the meta entry and its counterpart.
                    // Write the updated an evm state with the new conflict information.
                    let result = left.add_conflict_peers(
                        right.as_mut(),
                        &mut self.db,
                        current,
                        &mut updates,
                    );

                    // Reinsert the updated meta entries back into the meta_lookup set.
                    self.meta_lookup.insert(left);
                    if let Some(right) = right {
                        self.meta_lookup.insert(right);
                    }
                    result?;
                }
            }
        }
        Ok(updates)
    }
}
