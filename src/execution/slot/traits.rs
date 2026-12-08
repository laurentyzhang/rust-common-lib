//! Traits implemented by the CRDT namespaces stored in EVM slots.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_evm::revm::state::{EvmStorage, EvmStorageSlot};
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use crate::execution::workload::ID;
use crate::store::SlotStore;

/// Collects accepted states' changes to one CRDT namespace and writes them once into the shared
/// EVM state's pending deltas; only the persistent store applies them. Every CRDT namespace has
/// its own applier.
pub trait DeltaMerger {
    /// Pending changes of one owner in this namespace, collected from accepted states.
    type Delta: Default;

    /// Reads one accepted state's own changes over its base, among `slots` in this namespace, into
    /// `delta`, tagged with the state's `id`; touches no store.
    fn merge_from(delta: &mut Self::Delta, id: ID, slots: &EvmStorage) -> Result<(), codec::Error>;

    /// Writes `owner`'s collected `delta` into the pending deltas in `store`; the committed values
    /// stay unchanged.
    fn merge_into<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug;
}

/// Converts one CRDT namespace between its compact format and its indexed format, and applies its
/// pending deltas at the persistent store; each namespace knows its own keys and layout.
pub trait FormatConverter {
    /// Pending changes of one owner in this namespace.
    type Delta;

    /// Expands the value `key` belongs to, read in the compact format through `read`, and returns
    /// its slots in the indexed format; none once expanded.
    fn expand<E: From<codec::Error>>(
        key: U256,
        read: impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<HashMap<U256, EvmStorageSlot>, E>;

    /// Applies `owner`'s `delta` to its committed values in `store` and returns the changed ones in
    /// the compact format.
    fn compact<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug;

    /// Applies `owner`'s `delta` to its committed values in `store` and returns the changed ones in
    /// the indexed format, without holes.
    fn reindex<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug;
}
