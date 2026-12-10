use crate::common::codec;
use std::cell::RefCell;
use std::fmt::Debug;
use std::sync::Arc;

use alloy_evm::revm::state::{EvmState, EvmStorage};
use alloy_primitives::{Address, B256, U256};

use super::persistent::PersistentStore;
use crate::execution::workload::ID;

pub use super::error::Error;

pub trait PhysicalStore<K, V>: Send + Sync {
    fn contains_key(&self, key: &K) -> Result<bool, Error> {
        self.get(key).map(|value| value.is_some())
    }

    fn get(&self, key: &K) -> Result<Option<V>, Error>;
}

/// An optional physical store, as a cache's concurrency layer falls back on.
impl<K, V> PhysicalStore<K, V> for Option<Arc<dyn PhysicalStore<K, V>>> {
    /// Reads the key from the store; nothing without one.
    fn get(&self, key: &K) -> Result<Option<V>, Error> {
        self.as_ref().map_or(Ok(None), |store| store.get(key))
    }
}

/// Reads and writes 32-byte slots by owner and key, on whatever store sits underneath.
pub trait SlotStore {
    type Error;

    /// Reads `owner`'s slot `key`.
    fn read(&mut self, owner: Address, key: U256) -> Result<U256, Self::Error>;
    /// Writes `value` into `owner`'s slot `key`.
    fn write(&mut self, owner: Address, key: U256, value: U256) -> Result<(), Self::Error>;
}

/// A borrowed store serves as one, so a type can hold `&mut T` without a lifetime of its own.
impl<T: SlotStore> SlotStore for &mut T {
    type Error = T::Error;

    /// Reads through the borrowed store.
    fn read(&mut self, owner: Address, key: U256) -> Result<U256, Self::Error> {
        (**self).read(owner, key)
    }

    /// Writes through the borrowed store.
    fn write(&mut self, owner: Address, key: U256, value: U256) -> Result<(), Self::Error> {
        (**self).write(owner, key, value)
    }
}

/// A shared store serves as one, so several types can use one store at once.
impl<T: SlotStore> SlotStore for &RefCell<T> {
    type Error = T::Error;

    /// Reads through the shared store.
    fn read(&mut self, owner: Address, key: U256) -> Result<U256, Self::Error> {
        self.borrow_mut().read(owner, key)
    }

    /// Writes through the shared store.
    fn write(&mut self, owner: Address, key: U256, value: U256) -> Result<(), Self::Error> {
        self.borrow_mut().write(owner, key, value)
    }
}

/// Takes a block's changes into a persistent store: `buffer` the candidates, `stage` (a
/// placeholder), `commit` to prepare them and get the state root for consensus, then `flush` with
/// consensus's answer. Nothing is written before `flush(true)`.
pub trait Committer<K, V> {
    /// Holds a candidate state; a later call with the same `id` replaces it.
    fn buffer(&mut self, id: K, state: V);
    /// A placeholder; the persistent committers ignore it.
    fn stage(&mut self, accepted: Vec<K>) -> Result<(), Error>;
    /// Prepares the buffered states for writing, writing nothing; returns the state root they
    /// lead to when the store keeps a Merkle trie.
    fn commit(&mut self) -> Result<Option<B256>, Error>;
    /// Writes what `commit` prepared when `accept`, or discards it; either way the committer
    /// starts the next block empty.
    fn flush(&mut self, accept: bool) -> Result<(), Error>;
    /// Shares the persistent store this committer writes, for execution to read until the next
    /// flush; `None` when it writes none that execution reads.
    fn reader(&self) -> Option<Arc<PersistentStore>> {
        None
    }
}

/// Changes a committer folds into its store's committed values before writing them, converted into
/// the store's format; it writes every other change as is.
pub trait Foldable: Default {
    /// One owner's collected changes.
    type Delta;

    /// Whether slot `key` is one this folds.
    fn folds(key: U256) -> bool;

    /// Moves the slots this folds out of `incoming` into the collected changes, tagged with `id`;
    /// returns `incoming` with only the other slots left.
    fn merge_delta_from(&mut self, id: ID, incoming: EvmState) -> Result<EvmState, codec::Error>;

    /// Takes the collected changes, grouped by owner, and clears them.
    fn drain(&mut self) -> Vec<(Address, Self::Delta)>;

    /// Folds one owner's changes into its committed values in `store` and returns the changed
    /// slots in the compact format.
    fn compact<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<EvmStorage, Error>
    where
        S::Error: Debug;

    /// Folds one owner's changes into its committed values in `store` and returns the changed
    /// slots in the indexed format.
    fn reindex<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<EvmStorage, Error>
    where
        S::Error: Debug;
}
