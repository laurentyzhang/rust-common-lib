use crate::store;
use alloy_evm::revm::{DatabaseCommit, DatabaseRef, state::EvmState};

use super::super::store::OverlayWrite;
use super::StateDb;

impl<DB: DatabaseRef, Store: OverlayWrite> DatabaseCommit for StateDb<DB, Store> {
    fn commit(&mut self, other: EvmState) {
        if self.commit_error.is_none() {
            self.commit_error = self.overlay.apply(other, self.fallback.as_ref()).err();
        }
    }
}

impl<DB: DatabaseRef, Store: OverlayWrite> StateDb<DB, Store> {
    pub(in crate::execution) fn commit_with_original_slots(
        &mut self,
        other: EvmState,
    ) -> Result<(), store::Error> {
        self.overlay
            .apply_with_fallbacks(other, self.fallback.as_ref(), None)
    }
}

#[cfg(test)]
#[path = "tests/commit.rs"]
mod tests;
