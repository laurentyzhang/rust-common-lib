//! `Uuids`, the unique IDs `uuid()` hands out in a transaction.

use alloy_primitives::{B256, Keccak256};
use std::cell::Cell;

/// A transaction's unique IDs: each is the hash of the transaction's seed and how many came
/// before it, so no two calls get the same one and none touches state.
#[derive(Debug, Default)]
pub struct Uuids {
    seed: B256,
    taken: Cell<u64>,
}

/// Hands out IDs in order.
impl Uuids {
    /// Starts the IDs of the transaction with hash `seed`.
    pub fn new(seed: B256) -> Self {
        Self {
            seed,
            taken: Cell::new(0),
        }
    }

    /// Returns the next ID: keccak256(seed ‖ count taken).
    pub fn next(&self) -> B256 {
        let taken = self.taken.get();
        self.taken.set(taken + 1);
        let mut hasher = Keccak256::new();
        hasher.update(self.seed);
        hasher.update(taken.to_be_bytes());
        hasher.finalize()
    }
}
