//! Synchronous end-to-end runner: executes a batch, then commits it to the persistent store before
//! the next batch runs.

use crate::store;
use alloy_evm::block::{BlockExecutorFactory, ExecutableTxParts};
use alloy_evm::revm::context_interface::Transaction;
use alloy_evm::{Database, EvmFactory};
use alloy_op_evm::OpBlockExecutionCtx;
use alloy_primitives::B256;
use rayon::ThreadPool;
use std::io::Error;
use std::path::Path;
use std::sync::Arc;

use op_alloy::consensus::OpTxEnvelope;

use super::genesis;
use crate::execution::{
    ArcologyEvmFactory, ArcologyParaBlockExecutor, ParaBlockConfig,
    op::backend::PostExecEvmFactoryAdapter,
    workload::{JobResult, ReceiptStatus},
};
use crate::orchestrator::planner;
use crate::store::committer::PersistentStoreCommitter;
use crate::store::traits::Committer;

/// Everything a batch needs from execution to the persistent store: the executor's inputs, the
/// planner, and the committer that writes the persistent store and shares it for reading.
pub struct SyncBlockRunner<F, PDB: Database, S> {
    pub factory: F,
    pub pool: Arc<ThreadPool>,
    pub set_cumulative: S,
    pub planner: planner::Greedy<PDB>,
    pub committer: PersistentStoreCommitter,
}

/// Runs batches end to end, one at a time.
impl<F, PDB, S> SyncBlockRunner<F, PDB, S>
where
    F: BlockExecutorFactory<
            EvmFactory = PostExecEvmFactoryAdapter<ArcologyEvmFactory>,
            Transaction = OpTxEnvelope,
        > + Clone
        + Send
        + Sync
        + 'static,
    for<'b> F: BlockExecutorFactory<ExecutionCtx<'b> = OpBlockExecutionCtx>,
    <F::EvmFactory as EvmFactory>::Spec: Clone + Send + Sync,
    <F::EvmFactory as EvmFactory>::BlockEnv: Clone + Send + Sync,
    PDB: Database,
    F::Receipt: Clone + Send + ReceiptStatus,
    S: Fn(&mut F::Receipt, u64),
{
    /// Executes `transactions` as the batch numbered by the block env over the store the committer
    /// shares, buffers its changes in the committer, and commits it; returns the results and the
    /// state root.
    pub fn run<TxEnv, R>(
        &mut self,
        config: &ParaBlockConfig<F>,
        transactions: impl IntoIterator<Item = (TxEnv, R)>,
    ) -> Result<
        (
            Vec<JobResult<F::Receipt, <F::EvmFactory as EvmFactory>::HaltReason>>,
            Option<B256>,
        ),
        Error,
    >
    where
        TxEnv: Transaction,
        (TxEnv, R): Send + ExecutableTxParts<<F::EvmFactory as EvmFactory>::Tx, F::Transaction>,
    {
        let batch: u64 = config
            .env
            .block_env
            .number
            .try_into()
            .map_err(|_| Error::other("block number exceeds u64"))?;
        let store = self
            .committer
            .reader()
            .ok_or_else(|| Error::other("no committer shares a persistent store"))?;
        // The persistent store takes each generation's merged transitions as they come, to
        // prefetch for them; the block's final changes replace them.
        let committer = &mut self.committer;
        let (results, changes) = ArcologyParaBlockExecutor::execute_block(
            &self.factory,
            config,
            &self.pool,
            &self.set_cumulative,
            &store,
            &mut self.planner,
            transactions,
            &mut |changes| committer.buffer(batch, changes),
        )?;
        // Released before the flush, which needs the only handle on the store.
        drop(store);
        committer.buffer(batch, changes);
        let root = self
            .commit_block(vec![batch])
            .map_err(|error| Error::other(format!("failed to commit batch {batch}. {error}")))?;
        Ok((results, root))
    }

    /// At block end, stages `accepted` (a placeholder), prepares the block for its state root, and
    /// flushes it as if consensus accepted that root; returns the root.
    pub fn commit_block(&mut self, accepted: Vec<u64>) -> Result<Option<B256>, store::Error> {
        self.committer.stage(accepted)?;
        let root = self.committer.commit()?;
        // No consensus yet: the root is taken as accepted.
        self.committer.flush(true)?;
        Ok(root)
    }

    /// Commits the accounts of the genesis file at `path` as batch 0, before any block runs;
    /// returns the genesis state root.
    pub fn genesis(&mut self, path: impl AsRef<Path>) -> Result<Option<B256>, Error> {
        self.committer.buffer(0, genesis::load(path)?);
        self.commit_block(vec![0])
            .map_err(|error| Error::other(format!("failed to commit the genesis. {error}")))
    }
}

#[cfg(all(test, feature = "mdbx"))]
#[path = "tests/sync.rs"]
mod tests;
