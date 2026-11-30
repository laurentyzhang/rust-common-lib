use super::{Generation, JobResult, ReceiptStatus, TransactionGasLimit};
use crate::execution::evm::state::{StateOverlay, sharded};
use crate::execution::{ArcologyEvmFactory, ArcologyParaBlockExecutor, StateDb};
use crate::planner::{Planner, resolver::CommitDecision};
use crate::store::persistent::PersistentStore;
use alloy_evm::{
    Database, EvmEnv, EvmFactory,
    block::{BlockExecutorFactory, ExecutableTxParts},
    revm::state::EvmState,
};
use alloy_op_evm::{OpBlockExecutionCtx, post_exec::PostExecEvmFactoryAdapter};
use rayon::ThreadPool;
use std::io::Error;

/// Scheduled generations belonging to a block.
pub struct Block<Tx> {
    pub generations: Vec<Generation<Tx>>,
}

impl<Tx> Block<Tx> {
    /// Executes planned generations over `cache`, carrying unused gas forward after each
    /// generation, and hands `buffer` the merged transitions of the generations so far after each
    /// one but the last. Returns the results and the changes in the execution format; they are
    /// committed only once consensus accepts the block.
    #[allow(clippy::too_many_arguments)]
    pub fn run<F, PDB>(
        self,
        factory: &F,
        config: &ParaBlockConfig<F>,
        pool: &ThreadPool,
        set_cumulative: &impl Fn(&mut F::Receipt, u64),
        cache: &PersistentStore<'_>,
        planner: &mut Planner<PDB>,
        buffer: &mut impl FnMut(EvmState),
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
        PDB: Database,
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
            Some(cache),
        );
        let mut results = Vec::new();
        let mut remaining_gas = config.env.block_env.gas_limit;
        let last = self.generations.len().saturating_sub(1);
        for (index, generation) in self.generations.into_iter().enumerate() {
            planner.checker.set_gas_limit(remaining_gas);
            let (raws, next) =
                generation.run(factory, config, pool, &mut planner.checker, state)?;
            state = next;
            // A copy of the merged transitions so far; the last generation's go out with the block.
            if index < last {
                let mut merged = state.inner().clone().into_inner();
                merged.retain(|_, account| account.is_touched());
                buffer(merged);
            }
            remaining_gas -= raws.iter().filter_map(|raw| raw.gas_used()).sum::<u64>();
            results.extend(raws);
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

/// Settings shared by every worker of a block.
pub struct ParaBlockConfig<F: BlockExecutorFactory> {
    pub env: EvmEnv<<F::EvmFactory as EvmFactory>::Spec, <F::EvmFactory as EvmFactory>::BlockEnv>,
    pub ctx: OpBlockExecutionCtx,
}
