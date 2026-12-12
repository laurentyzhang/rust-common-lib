use super::join::Trigger;
use super::{ID, JobResult, JobSequence, ReceiptStatus, TransactionGasLimit};
use crate::execution::evm::state::sharded;
use crate::execution::hooks::multiprocessor::Runner;
use crate::orchestrator::scheduler::sender::{Sender, SenderNonceOffset};
use alloy_evm::{
    EvmFactory,
    block::{BlockExecutorFactory, ExecutableTxParts},
    revm::{DatabaseRef, state::EvmState},
};
use alloy_op_evm::{OpBlockExecutionCtx, post_exec::PostExecEvmFactoryAdapter};
use rayon::{ThreadPool, prelude::*};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io::Error,
    sync::Arc,
};

use crate::execution::{ArcologyEvmFactory, EvmStateCommitter, ParaBlockConfig, StateDb, key::Key};
use crate::orchestrator::resolver::Checker;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Generation<Tx> {
    pub sequences: Vec<JobSequence<Tx>>,
    /// The global indexes of the joiners deferred into this generation from their triggers'.
    pub deferred: BTreeSet<u64>,
}

impl<Tx> Default for Generation<Tx> {
    fn default() -> Self {
        Self {
            sequences: Vec::new(),
            deferred: BTreeSet::new(),
        }
    }
}

impl<Tx> Generation<Tx> {
    /// Runs each parallel sequence with its own gas budget against the block `state`, its slots read
    /// as stored, the earlier generations' pending changes included. Each deferred joiner first takes
    /// every entry of its callee's trigger list; a joiner not accepted fails alone, its triggers
    /// untouched. Then folds the finalized sequence states into the block state, deletes the taken
    /// entries from it, whatever the joiners' verdicts, and returns it.
    #[allow(clippy::type_complexity)]
    pub fn run<F, Fallback, const N: usize>(
        mut self,
        factory: &F,
        config: &ParaBlockConfig<F>,
        pool: &ThreadPool,
        checker: &mut impl Checker<Key>,
        state: StateDb<Fallback, sharded::Sharded<N>>,
        runner: &Runner,
    ) -> Result<
        (
            Vec<JobResult<F::Receipt, <F::EvmFactory as EvmFactory>::HaltReason>>,
            StateDb<Fallback, sharded::Sharded<N>>,
        ),
        Error,
    >
    where
        F: BlockExecutorFactory<EvmFactory = PostExecEvmFactoryAdapter<ArcologyEvmFactory>>
            + Send
            + Sync,
        for<'a> F: BlockExecutorFactory<ExecutionCtx<'a> = OpBlockExecutionCtx>,
        <F::EvmFactory as EvmFactory>::Spec: Clone + Send + Sync,
        <F::EvmFactory as EvmFactory>::BlockEnv: Clone + Send + Sync,
        Fallback: DatabaseRef + Send + Sync + std::fmt::Debug + 'static,
        F::Receipt: Clone + Send + ReceiptStatus,
        Tx: Send
            + TransactionGasLimit
            + ExecutableTxParts<<F::EvmFactory as EvmFactory>::Tx, F::Transaction>,
    {
        // Each deferred joiner takes every entry of its callee's trigger list as the generation starts.
        let state = RefCell::new(state);
        let mut taken = Vec::new();
        for job in self
            .sequences
            .iter_mut()
            .flat_map(|sequence| &mut sequence.jobs)
        {
            if !self.deferred.contains(&job.id.global) {
                continue;
            }
            let mut list = Trigger::list(&state, job.meta.id);
            for index in 0..list.length().map_err(Error::other)? {
                if let Some((key, gas_price)) = list.get_at(index).map_err(Error::other)? {
                    job.triggers.push(Trigger {
                        sender: key.sender,
                        gas_price,
                        prepaid_gas: job.meta.trigger_prepaid_gas,
                    });
                    taken.push((job.meta.id, key));
                }
            }
        }
        let state = state.into_inner();

        // Shared by the sequences and their multiprocessor readers until they all end.
        let state = Arc::new(state);
        // Execute sequences in parallel while preserving their planned order.
        let results: Result<Vec<_>, Error> = pool.install(|| {
            std::mem::take(&mut self.sequences)
                .into_par_iter()
                .map(|sequence| {
                    let gas_limit = sequence.gas_limit()?;
                    sequence.execute(
                        factory,
                        &state,
                        config.env.clone(),
                        config.ctx.clone(),
                        gas_limit,
                        runner,
                    )
                })
                .collect()
        });
        let sequences = results?;
        // Export each job's accesses and state changes to the checker.
        for (raws, _) in &sequences {
            for raw in raws {
                checker.import(raw.to_records(raw.id));
            }
        }

        // Check gas limits, numeric bounds, and conflicts between sequences.
        let verdicts = checker.check();
        let mut decided = Vec::with_capacity(sequences.len());
        for (mut results, mut committed) in sequences {
            // Attach checker decisions, then reject jobs dependent on an earlier rejection.
            for raw in &mut results {
                if let Ok(index) = verdicts.binary_search_by_key(&raw.id, |verdict| verdict.id) {
                    raw.verdict = verdicts[index].clone();
                }
            }
            JobSequence::<Tx>::assign_verdicts(results.iter_mut().map(|raw| &mut raw.verdict));
            // Rebuild affected sequences using finalized job results.
            if !JobSequence::<Tx>::is_all_accepted(&results) {
                committed = JobSequence::<Tx>::rebuild_sequence_state(&mut results, &state)?;
            }
            decided.push((results, committed));
        }
        let state = Arc::into_inner(state).expect("the sequences' readers end with them");

        // Fold the finalized sequence states into the block state in their scheduled order.
        let finalized = decided
            .iter_mut()
            .filter_map(|(results, committed)| {
                results
                    .first()
                    .map(|raw| (raw.id, std::mem::take(committed)))
            })
            .collect::<Vec<_>>();
        let state = Self::fold(state, finalized)?;

        // The engine deletes the taken entries, outside the joiners' transactions.
        let state = RefCell::new(state);
        for (callee, key) in taken {
            Trigger::list(&state, callee)
                .delete(&key)
                .map_err(Error::other)?;
        }
        let state = state.into_inner();
        let raws = decided
            .into_iter()
            .flat_map(|(results, _)| results)
            .collect();
        Ok((raws, state))
    }

    /// Folds the finalized sequence states into the block `state` in their scheduled order.
    fn fold<Fallback, const N: usize>(
        state: StateDb<Fallback, sharded::Sharded<N>>,
        finalized: Vec<(ID, EvmState)>,
    ) -> Result<StateDb<Fallback, sharded::Sharded<N>>, Error>
    where
        Fallback: DatabaseRef + Sync,
    {
        let mut committer = EvmStateCommitter::with_state(state);
        for (id, committed) in finalized {
            committer.buffer(id, committed);
        }
        committer.commit()
    }

    /// Sets each job ID's generation to the supplied index and its sequence/job
    /// fields to their zero-based positions, preserving the block and global transaction index.
    pub(crate) fn assign_ids(&mut self, generation: u64) {
        for (sequence, jobs) in self.sequences.iter_mut().enumerate() {
            for (job, scheduled) in jobs.jobs.iter_mut().enumerate() {
                scheduled.id.generation = generation;
                scheduled.id.sequence = sequence as u64;
                scheduled.id.job = job as u64;
            }
        }
    }

    /// Rebuilds nonce offsets for the supplied generation without reordering jobs.
    /// For each sender in a sequence, counts that sender's jobs before its first
    /// job in the generation's nonce and ID ordering. Stores one offset per
    /// sender, including zero offsets, in sender-address order.
    pub(crate) fn new(mut sequences: Vec<JobSequence<Tx>>) -> Self {
        let mut tx_by_sender = BTreeMap::<Sender, Vec<(u64, u64, usize)>>::new();
        for (sequence_index, sequence) in sequences.iter_mut().enumerate() {
            sequence.nonce_offsets.clear();
            for job in &sequence.jobs {
                tx_by_sender.entry(job.sender).or_default().push((
                    job.nonce,
                    job.id.global,
                    sequence_index,
                ));
            }
        }

        for (sender, mut tx) in tx_by_sender {
            tx.sort_unstable_by_key(|(nonce, id, _)| (*nonce, *id));
            let mut with_offset = BTreeSet::new();
            for (offset, (_, _, sequence_index)) in tx.into_iter().enumerate() {
                if with_offset.insert(sequence_index) {
                    sequences[sequence_index]
                        .nonce_offsets
                        .push(SenderNonceOffset {
                            sender,
                            offset: offset as u64,
                        });
                }
            }
        }

        Self {
            sequences,
            deferred: BTreeSet::new(),
        }
    }
}
