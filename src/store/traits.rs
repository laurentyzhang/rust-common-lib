use alloy_primitives::{Address, B256, U256};
use std::sync::Arc;

use super::persistent::PersistentStore;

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
