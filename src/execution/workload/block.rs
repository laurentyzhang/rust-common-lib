use super::{Generation, ID, Job, JobResult, ReceiptStatus, TransactionGasLimit};
use crate::execution::evm::state::{StateOverlay, sharded};
use crate::execution::hooks::multiprocessor::{
    IMultiprocessor, MAX_DEPTH, MAX_JOBS, MAX_VMS, Runner,
};
use crate::execution::{ArcologyEvmFactory, ArcologyParaBlockExecutor, ArcologyTx, StateDb};
use crate::orchestrator::{
    planner::{PassThrough, Plan},
    resolver::CommitDecision,
};
use alloy_consensus::transaction::Recovered;
use alloy_evm::{
    EvmEnv, EvmFactory, FromRecoveredTx,
    block::{BlockExecutorFactory, ExecutableTxParts},
    revm::{DatabaseRef, database_interface::WrapDatabaseRef, state::EvmState},
};
use alloy_op_evm::{OpBlockExecutionCtx, post_exec::PostExecEvmFactoryAdapter};
use alloy_primitives::{Bytes, TxKind};
use op_alloy::consensus::{OpTxEnvelope, TxDeposit};
use rayon::ThreadPool;
use std::fmt::Debug;
use std::io::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Scheduled generations belonging to a block.
pub struct Block<Tx> {
    pub generations: Vec<Generation<Tx>>,
}

impl<Tx> Block<Tx> {
    /// Executes planned generations over `cache`, carrying unused gas forward after each
    /// generation, and hands `buffer` the merged transitions of the generations so far after each
    /// one but the last; every EVM gets `runner` for its multiprocessor jobs. A generation followed
    /// by joiners is kept, its results open, until the next one is decided. Returns the results
    /// and the changes in the execution format; they are committed only once consensus accepts the
    /// block. `cache` is the persistent store for a block, or the caller's view for jobs.
    #[allow(clippy::too_many_arguments)]
    pub fn run<F, P, Base>(
        self,
        factory: &F,
        config: &ParaBlockConfig<F>,
        pool: &ThreadPool,
        set_cumulative: &impl Fn(&mut F::Receipt, u64),
        cache: &Arc<Base>,
        planner: &mut P,
        buffer: &mut impl FnMut(EvmState),
        runner: &Runner,
    ) -> Result<
        (
            Vec<JobResult<F::Receipt, <F::EvmFactory as EvmFactory>::HaltReason>>,
            EvmState,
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
        P: Plan,
        Base: DatabaseRef + Send + Sync + Debug + ?Sized + 'static,
        F::Receipt: Clone + Send + ReceiptStatus,
        Tx: Send
            + TransactionGasLimit
            + ExecutableTxParts<<F::EvmFactory as EvmFactory>::Tx, F::Transaction>,
    {
        // Shared by all sequences over the cache; each generation adds its sequences' balance and
        // nonce deltas.
        let mut state: StateDb<_, sharded::Sharded> = StateDb::with_fallback(
            StateOverlay::new(
                sharded::Sharded::new(),
                StateOverlay::add_balance_nonce_deltas,
            ),
            Some(cache.clone()),
        );
        let mut results = Vec::new();
        let mut remaining_gas = config.env.block_env.gas_limit;
        // The kept generation and its results.
        let mut previous = None;
        let mut generations = self.generations.into_iter().peekable();
        while let Some(generation) = generations.next() {
            planner.checker().set_gas_limit(remaining_gas);
            let keep = generations
                .peek()
                .is_some_and(|next| !next.triggers.is_empty());
            let (kept, mut earlier) = previous.take().unzip();
            let (raws, next, kept) = generation.run(
                factory,
                config,
                pool,
                planner.checker(),
                state,
                kept.zip(earlier.as_deref_mut()),
                keep,
                runner,
            )?;
            state = next;
            results.extend(earlier.into_iter().flatten());
            // A copy of the merged transitions so far; the last generation's go out with the block.
            if generations.peek().is_some() {
                let mut merged = state.inner().clone().into_inner();
                merged.retain(|_, account| account.is_touched());
                buffer(merged);
            }
            remaining_gas -= raws.iter().filter_map(|raw| raw.gas_used()).sum::<u64>();
            match kept {
                Some(kept) => previous = Some((kept, raws)),
                None => results.extend(raws),
            }
        }

        // The block's results, without accounts only read, in the execution format.
        let mut merged = state.into_inner();
        merged.retain(|_, account| account.is_touched());
        let mut block_db = StateDb::with_fallback(
            StateOverlay::new(merged, StateOverlay::copy_balance_nonce),
            Some(cache),
        );

        let metadata = planner
            .build_conflict_meta_updates(
                results
                    .iter()
                    .filter(|raw| raw.verdict.decision != CommitDecision::Pending)
                    .map(|raw| &raw.verdict),
                block_db.inner(),
            )
            .map_err(Error::other)?;
        block_db
            .commit_with_original_slots(metadata)
            .map_err(|error| Error::other(format!("failed to commit planner metadata. {error}")))?;

        Ok((
            ArcologyParaBlockExecutor::finish_block(results, set_cumulative),
            block_db.into_inner(),
        ))
    }
}

/// Builds the runner `run` calls on EVMs at nesting `depth`. It declines past the depth, job or
/// sub-EVM limit; otherwise it turns the jobs into deposits from the origin, plans them with a
/// pass-through planner, one job per sequence, and runs them as a block over the caller's view,
/// with the block's checkers and merge. A top-level runner starts a fresh sub-EVM budget per call;
/// a nested one shares `vms` with its tree.
pub(crate) fn job_runner<F>(
    factory: F,
    config: ParaBlockConfig<F>,
    pool: Arc<ThreadPool>,
    depth: u8,
    vms: Option<Arc<AtomicUsize>>,
) -> Runner
where
    F: BlockExecutorFactory<
            EvmFactory = PostExecEvmFactoryAdapter<ArcologyEvmFactory>,
            Transaction = OpTxEnvelope,
        > + Clone
        + Send
        + Sync
        + 'static,
    for<'a> F: BlockExecutorFactory<ExecutionCtx<'a> = OpBlockExecutionCtx>,
    <F::EvmFactory as EvmFactory>::Spec: Clone + Send + Sync,
    <F::EvmFactory as EvmFactory>::BlockEnv: Clone + Send + Sync,
    F::Receipt: Clone + Send + ReceiptStatus,
{
    Arc::new(move |origin, gas_limit, jobs, view| {
        if depth >= MAX_DEPTH || jobs.len() > MAX_JOBS {
            return Ok(None);
        }
        let vms = vms.clone().unwrap_or_default();
        if vms.fetch_add(jobs.len(), Ordering::Relaxed) + jobs.len() > MAX_VMS {
            return Ok(None);
        }
        let block: u64 = config
            .env
            .block_env
            .number
            .try_into()
            .map_err(|_| "block number exceeds u64".to_string())?;
        // Deposits need no signature and pay no fee; their gas is charged to the `run` call.
        let jobs = jobs.into_iter().enumerate().map(|(index, job)| {
            let tx = OpTxEnvelope::from(TxDeposit {
                from: origin,
                to: TxKind::Call(job.target),
                gas_limit,
                input: job.data,
                ..Default::default()
            });
            let env = ArcologyTx::from_recovered_tx(&tx, origin);
            Job::new(
                ID::new(block, index as u64),
                (env, Recovered::new_unchecked(tx, origin)),
            )
        });
        let mut planner = PassThrough::new(WrapDatabaseRef(view.clone()));
        let plan = planner.plan(jobs).map_err(|error| error.to_string())?;
        let nested = job_runner(
            factory.clone(),
            ParaBlockConfig {
                env: config.env.clone(),
                ctx: config.ctx.clone(),
            },
            pool.clone(),
            depth + 1,
            Some(vms),
        );
        let (mut results, changes) = plan
            .run(
                &factory,
                &config,
                &pool,
                &|_, _| {},
                &view,
                &mut planner,
                &mut |_| {},
                &nested,
            )
            .map_err(|error| error.to_string())?;
        // A rejected job reads as reverted and keeps only its gas. The accepted jobs' access
        // counts, logs and loaded accounts and slots go to the caller, like their changes.
        let mut accesses = Vec::new();
        let mut logs = Vec::new();
        let mut loads = Vec::new();
        let outcomes = results
            .iter_mut()
            .map(|raw| {
                let gas = raw.gas_used().unwrap_or_default();
                let accepted = raw.verdict.decision == CommitDecision::Accepted;
                if accepted {
                    accesses.append(&mut raw.inspector_record);
                }
                let (success, return_data) = match raw.result_and_state() {
                    Ok(executed) => {
                        if accepted {
                            logs.extend_from_slice(executed.result.logs());
                            loads.extend(executed.state.iter().map(|(address, account)| {
                                (*address, account.storage.keys().copied().collect())
                            }));
                        }
                        (
                            executed.result.is_success(),
                            executed.result.output().cloned().unwrap_or_default(),
                        )
                    }
                    Err(_) => (false, Bytes::new()),
                };
                (
                    IMultiprocessor::JobResult {
                        success,
                        returnData: return_data,
                    },
                    gas,
                )
            })
            .collect();
        Ok(Some((outcomes, changes, accesses, logs, loads)))
    })
}

/// Settings shared by every worker of a block.
pub struct ParaBlockConfig<F: BlockExecutorFactory> {
    pub env: EvmEnv<<F::EvmFactory as EvmFactory>::Spec, <F::EvmFactory as EvmFactory>::BlockEnv>,
    pub ctx: OpBlockExecutionCtx,
}
