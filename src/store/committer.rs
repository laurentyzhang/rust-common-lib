//! `PersistentStoreCommitter`, the persistent store's committer: every registered committer, fed the
//! same batches. It knows nothing of the stores behind them.

use crate::store;
use alloy_evm::revm::state::EvmState;
use alloy_primitives::B256;
use rayon::prelude::*;

use crate::store::persistent::PersistentStore;
use crate::store::traits::Committer;
use std::sync::Arc;

/// Commits a block into the persistent store through every registered committer, such as the
/// cache's and MDBX's, all fed the same batches, prepared and flushed in parallel.
#[derive(Default)]
pub struct PersistentStoreCommitter {
    committers: Vec<Box<dyn Committer<u64, EvmState> + Send>>,
}

/// Registration of the committers.
impl PersistentStoreCommitter {
    /// Registers a committer, such as `PhysicalStoreCacheCommitter` or `LocalMdbxCommitter`, to take
    /// the same batches.
    pub fn register(&mut self, committer: Box<dyn Committer<u64, EvmState> + Send>) {
        self.committers.push(committer);
    }
}

/// Hands every call to every registered committer.
impl Committer<u64, EvmState> for PersistentStoreCommitter {
    /// Hands the batch's changes to every committer; the last one takes them without a copy.
    fn buffer(&mut self, batch: u64, changes: EvmState) {
        let Some((last, rest)) = self.committers.split_last_mut() else {
            return;
        };
        for committer in rest {
            committer.buffer(batch, changes.clone());
        }
        last.buffer(batch, changes);
    }

    /// Stages the accepted batches in every committer.
    fn stage(&mut self, accepted: Vec<u64>) -> Result<(), store::Error> {
        for committer in &mut self.committers {
            committer.stage(accepted.clone())?;
        }
        Ok(())
    }

    /// Prepares every committer in parallel and returns the first error, or else the first state
    /// root a committer returns.
    fn commit(&mut self) -> Result<Option<B256>, store::Error> {
        let roots = self
            .committers
            .par_iter_mut()
            .map(|committer| committer.commit())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(roots.into_iter().flatten().next())
    }

    /// Flushes every committer in parallel with consensus's answer and returns the first error.
    fn flush(&mut self, accept: bool) -> Result<(), store::Error> {
        self.committers
            .par_iter_mut()
            .try_for_each(|committer| committer.flush(accept))
    }

    /// Returns the store of the first committer that shares one.
    fn reader(&self) -> Option<Arc<PersistentStore>> {
        self.committers
            .iter()
            .find_map(|committer| committer.reader())
    }
}
