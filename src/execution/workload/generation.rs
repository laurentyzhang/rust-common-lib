use super::join::Trigger;
use super::{ID, JobResult, JobSequence, ReceiptStatus, TransactionGasLimit};
use crate::crdt::state::CrdtDelta;
use crate::execution::CrdtSlot;
use crate::execution::evm::state::sharded;
use crate::execution::hooks::multiprocessor::Runner;
use crate::orchestrator::scheduler::sender::{Sender, SenderNonceOffset};
use crate::store::{concurrent, persistent::CacheKey};
use alloy_evm::{
    EvmFactory,
    block::{BlockExecutorFactory, ExecutableTxParts},
    revm::{DatabaseRef, state::EvmState},
};
use alloy_op_evm::{OpBlockExecutionCtx, post_exec::PostExecEvmFactoryAdapter};
use rayon::{ThreadPool, prelude::*};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Error,
    sync::Arc,
};

use crate::execution::{ArcologyEvmFactory, EvmStateCommitter, ParaBlockConfig, StateDb, key::Key};
use crate::orchestrator::resolver::{Checker, CommitDecision, Reason};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Generation<Tx> {
    pub sequences: Vec<JobSequence<Tx>>,
    /// Each joiner's global index, with the global indexes of its triggers in the previous
    /// generation.
    pub triggers: BTreeMap<u64, Vec<u64>>,
}

/// A decided generation, kept until the next one is decided so that the next one's rejected
/// joiners can fail its triggers: the block state before it and its finalized sequence states.
pub struct Kept<DB> {
    pub base: DB,
    pub finalized: Vec<(ID, EvmState)>,
}

impl<Tx> Default for Generation<Tx> {
    fn default() -> Self {
        Self {
            sequences: Vec::new(),
            triggers: BTreeMap::new(),
        }
    }
}

impl<Tx> Generation<Tx> {
    /// Runs each parallel sequence with its own gas budget against the block `state`, read merged:
    /// the earlier generations' pending changes as committed values. Each joiner first takes its
    /// triggers accepted and succeeded in the `previous` generation, kept with its results. A
    /// joiner not accepted fails its triggers, and both generations are refolded from the kept
    /// base. Then folds the finalized sequence states into the block state and returns it, with
    /// this generation kept when `keep`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn run<F, Fallback, const N: usize>(
        mut self,
        factory: &F,
        config: &ParaBlockConfig<F>,
        pool: &ThreadPool,
        checker: &mut impl Checker<Key>,
        state: StateDb<Fallback, sharded::Sharded<N>>,
        mut previous: Option<(
            Kept<StateDb<Fallback, sharded::Sharded<N>>>,
            &mut [JobResult<F::Receipt, <F::EvmFactory as EvmFactory>::HaltReason>],
        )>,
        keep: bool,
        runner: &Runner,
    ) -> Result<
        (
            Vec<JobResult<F::Receipt, <F::EvmFactory as EvmFactory>::HaltReason>>,
            StateDb<Fallback, sharded::Sharded<N>>,
            Option<Kept<StateDb<Fallback, sharded::Sharded<N>>>>,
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
        Fallback: DatabaseRef + Clone + Send + Sync + std::fmt::Debug + 'static,
        F::Receipt: Clone + Send + ReceiptStatus,
        Tx: Send
            + TransactionGasLimit
            + ExecutableTxParts<<F::EvmFactory as EvmFactory>::Tx, F::Transaction>,
    {
        // Each joiner takes its triggers that were accepted and succeeded.
        if let Some((_, results)) = &mut previous {
            for job in self
                .sequences
                .iter_mut()
                .flat_map(|sequence| &mut sequence.jobs)
            {
                let Some(indexes) = self.triggers.get(&job.id.global) else {
                    continue;
                };
                for raw in results.iter_mut() {
                    if indexes.contains(&raw.id.global)
                        && raw.verdict.decision == CommitDecision::Accepted
                        && matches!(raw.result_and_state(), Ok(executed) if executed.result.is_success())
                    {
                        job.triggers.push(Trigger {
                            sender: raw.sender,
                            gas_price: raw.gas_price,
                            prepaid_gas: job.meta.trigger_prepaid_gas,
                            gas_used: raw.gas_used().unwrap_or_default(),
                        });
                    }
                }
            }
        }

        // Shared through a merging concurrency layer by the sequences and their multiprocessor
        // readers until they all end.
        let state = Arc::new(concurrent::Layer::<_, CrdtSlot, CacheKey, CrdtDelta>::new(
            state,
            self.sequences.len().max(1),
        ));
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
        let mut state = Arc::into_inner(state)
            .expect("the sequences' readers end with them")
            .into_inner();

        // Failed triggers change the previous generation: refold it on its base, then this one
        // on top, from the kept and rebuilt sequence states; nothing runs again.
        if let Some((
            Kept {
                base,
                mut finalized,
            },
            results,
        )) = previous
            && self.fail_triggers(&mut decided, results)
        {
            let base = Self::rebuild(
                base,
                results
                    .chunk_by_mut(|left, right| left.id.sequence == right.id.sequence)
                    .zip(finalized.iter_mut().map(|(_, committed)| committed))
                    .collect(),
            )?;
            state = Self::rebuild(
                Self::fold(base, finalized)?,
                decided
                    .iter_mut()
                    .map(|(results, committed)| (results.as_mut_slice(), committed))
                    .collect(),
            )?;
        }

        // Fold the finalized sequence states into the block state in their scheduled order.
        let finalized = decided
            .iter_mut()
            .filter_map(|(results, committed)| {
                results
                    .first()
                    .map(|raw| (raw.id, std::mem::take(committed)))
            })
            .collect::<Vec<_>>();
        let kept = keep.then(|| Kept {
            base: state.clone(),
            finalized: finalized.clone(),
        });
        let state = Self::fold(state, finalized)?;
        let raws = decided
            .into_iter()
            .flat_map(|(results, _)| results)
            .collect();
        Ok((raws, state, kept))
    }

    /// Fails the accepted triggers of every joiner in `decided` not accepted, as a sequence fails:
    /// with the jobs after them in their sequences of the `previous` generation, then the jobs in
    /// `decided` that read what those wrote, with the jobs after them, until no joiner fails anew.
    /// Returns whether a job of the previous generation failed.
    fn fail_triggers<R: ReceiptStatus, H: Clone>(
        &self,
        decided: &mut [(Vec<JobResult<R, H>>, EvmState)],
        previous: &mut [JobResult<R, H>],
    ) -> bool {
        let mut joiners = decided
            .iter()
            .flat_map(|(results, _)| results)
            .filter(|raw| {
                self.triggers.contains_key(&raw.id.global)
                    && raw.verdict.decision != CommitDecision::Accepted
            })
            .map(|raw| raw.id)
            .collect::<Vec<_>>();
        if joiners.is_empty() {
            return false;
        }
        // The keys each job here read.
        let reads = decided
            .iter()
            .flat_map(|(results, _)| results)
            .map(|raw| {
                let keys = raw
                    .to_records(raw.id)
                    .into_iter()
                    .filter(|record| {
                        let operations = record.data.operations;
                        operations.reads.count() > 0 || operations.existence_checks.count() > 0
                    })
                    .map(|record| record.key)
                    .collect::<Vec<_>>();
                (raw.id.global, keys)
            })
            .collect::<HashMap<_, _>>();
        let mut failed = false;
        while !joiners.is_empty() {
            let accepted = previous
                .iter()
                .filter(|raw| raw.verdict.decision == CommitDecision::Accepted)
                .map(|raw| raw.id.global)
                .collect::<BTreeSet<_>>();
            for joiner in joiners.drain(..) {
                for raw in previous.iter_mut() {
                    if self.triggers[&joiner.global].contains(&raw.id.global)
                        && accepted.contains(&raw.id.global)
                    {
                        raw.verdict.decision = CommitDecision::Rejected;
                        raw.verdict
                            .conflicts
                            .push((raw.id, Reason::Dependency(joiner)));
                    }
                }
            }
            for sequence in
                previous.chunk_by_mut(|left, right| left.id.sequence == right.id.sequence)
            {
                JobSequence::<Tx>::assign_verdicts(sequence.iter_mut().map(|raw| &mut raw.verdict));
            }

            // The keys the newly failed jobs wrote, each with its writer.
            let written = previous
                .iter()
                .filter(|raw| {
                    accepted.contains(&raw.id.global)
                        && raw.verdict.decision != CommitDecision::Accepted
                })
                .flat_map(|raw| {
                    raw.to_records(raw.id)
                        .into_iter()
                        .filter(|record| {
                            let operations = record.data.operations;
                            operations.writes.count() > 0
                                || operations.deltas.count() > 0
                                || operations.removes.count() > 0
                        })
                        .map(|record| (record.key, raw.id))
                })
                .collect::<HashMap<_, _>>();
            failed |= previous.iter().any(|raw| {
                accepted.contains(&raw.id.global)
                    && raw.verdict.decision != CommitDecision::Accepted
            });

            // Reject the jobs here that read them, then the jobs after them; a joiner among them
            // fails its triggers next.
            for (results, _) in decided.iter_mut() {
                let accepted = results
                    .iter()
                    .filter(|raw| raw.verdict.decision == CommitDecision::Accepted)
                    .map(|raw| raw.id.global)
                    .collect::<BTreeSet<_>>();
                for raw in results.iter_mut() {
                    if raw.verdict.decision != CommitDecision::Accepted {
                        continue;
                    }
                    if let Some(writer) = reads[&raw.id.global]
                        .iter()
                        .find_map(|key| written.get(key))
                    {
                        raw.verdict.decision = CommitDecision::Rejected;
                        raw.verdict
                            .conflicts
                            .push((raw.id, Reason::Dependency(*writer)));
                    }
                }
                JobSequence::<Tx>::assign_verdicts(results.iter_mut().map(|raw| &mut raw.verdict));
                joiners.extend(
                    results
                        .iter()
                        .filter(|raw| {
                            accepted.contains(&raw.id.global)
                                && raw.verdict.decision != CommitDecision::Accepted
                                && self.triggers.contains_key(&raw.id.global)
                        })
                        .map(|raw| raw.id),
                );
            }
        }
        failed
    }

    /// Rebuilds the finalized state of every sequence with a job not accepted over `state`, read
    /// through a merging concurrency layer, and returns `state`.
    fn rebuild<R: ReceiptStatus, H: Clone, Fallback, const N: usize>(
        state: StateDb<Fallback, sharded::Sharded<N>>,
        sequences: Vec<(&mut [JobResult<R, H>], &mut EvmState)>,
    ) -> Result<StateDb<Fallback, sharded::Sharded<N>>, Error>
    where
        Fallback: DatabaseRef + Send + Sync + std::fmt::Debug + 'static,
    {
        let state = concurrent::Layer::<_, CrdtSlot, CacheKey, CrdtDelta>::new(state, 1);
        for (results, committed) in sequences {
            if !JobSequence::<Tx>::is_all_accepted(results) {
                *committed = JobSequence::<Tx>::rebuild_sequence_state(results, &state)?;
            }
        }
        Ok(state.into_inner())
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
            triggers: BTreeMap::new(),
        }
    }
}
