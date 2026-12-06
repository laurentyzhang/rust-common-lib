//! `StateDb`, an EVM state overlay over an optional fallback database.

use crate::store;
use alloy_evm::revm::{database_interface::EmptyDB, state::EvmState};

use super::super::overlay::StateOverlay;
use super::super::store::OverlayWrite;

#[derive(Debug)]
pub struct StateDb<DB = EmptyDB, Store = EvmState> {
    pub(in crate::execution::evm::state) overlay: StateOverlay<Store>,
    pub(in crate::execution::evm::state) fallback: Option<DB>,
    pub(in crate::execution::evm::state) commit_error: Option<store::Error>,
}

impl StateDb {
    pub fn new(overlay: EvmState) -> Self {
        Self {
            overlay: StateOverlay::new(overlay, StateOverlay::copy_balance_nonce),
            fallback: None,
            commit_error: None,
        }
    }
}

impl Default for StateDb {
    fn default() -> Self {
        Self::new(EvmState::default())
    }
}

impl<DB, Store> StateDb<DB, Store> {
    pub fn with_fallback(overlay: StateOverlay<Store>, fallback: Option<DB>) -> Self {
        Self {
            overlay,
            fallback,
            commit_error: None,
        }
    }

    /// Returns the first commit error, which prevents subsequent commits.
    pub fn commit_error(&self) -> Option<&store::Error> {
        self.commit_error.as_ref()
    }

    pub fn inner(&self) -> &Store {
        self.overlay.inner()
    }

    pub fn inner_mut(&mut self) -> &mut Store {
        self.overlay.inner_mut()
    }
}

/// Copies the overlay and the fallback; the copy starts without a commit error.
impl<DB: Clone, Store: Clone> Clone for StateDb<DB, Store> {
    /// Returns a copy over the same fallback.
    fn clone(&self) -> Self {
        Self::with_fallback(self.overlay.clone(), self.fallback.clone())
    }
}

impl<DB, Store: OverlayWrite> StateDb<DB, Store> {
    /// Recover the owned EVM state.
    pub fn into_inner(self) -> EvmState {
        self.overlay.into_inner()
    }
}
