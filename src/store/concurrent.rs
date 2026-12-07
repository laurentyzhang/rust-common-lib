//! The concurrency layer: entries loaded once from a fallback, on first read, and shared by parallel
//! readers.

use alloy_evm::revm::DatabaseRef;
use alloy_evm::revm::state::{AccountInfo, Bytecode};
use alloy_primitives::map::{DefaultHashBuilder, HashMap};
use alloy_primitives::{Address, B256, U256};
use std::fmt::Debug;
use std::hash::{BuildHasher, Hash};
use std::sync::RwLock;

use crate::store;
use crate::store::persistent::Loadable;

/// A layer over `fallback` holding entries of `V`, each loaded from it as `V` loads itself, split
/// into shards, each a map behind its own lock: a hit takes its shard's read lock, a miss its write
/// lock, so only one reader loads a key.
pub struct Layer<DB, V: Loadable<DB>> {
    /// Where misses load from.
    fallback: DB,
    /// The maps; a key lives in the shard its hash picks.
    shards: Box<[RwLock<HashMap<V::Key, V>>]>,
    /// Picks a key's shard.
    hasher: DefaultHashBuilder,
}

/// Construction, reads that load on a miss, and draining.
impl<DB, V: Loadable<DB>> Layer<DB, V>
where
    V::Key: Eq + Hash + Clone,
{
    /// Creates an empty layer of `shards` shards over `fallback`.
    pub fn new(fallback: DB, shards: usize) -> Self {
        Self {
            fallback,
            shards: (0..shards)
                .map(|_| RwLock::new(HashMap::default()))
                .collect(),
            hasher: DefaultHashBuilder::default(),
        }
    }

    /// Keeps the entries over `fallback` instead.
    pub fn with_fallback(self, fallback: DB) -> Self {
        Self { fallback, ..self }
    }

    /// Returns the fallback.
    pub fn fallback(&self) -> &DB {
        &self.fallback
    }

    /// Returns the fallback, dropping the entries.
    pub fn into_inner(self) -> DB {
        self.fallback
    }

    /// Returns the shard holding `key`.
    fn shard(&self, key: &V::Key) -> &RwLock<HashMap<V::Key, V>> {
        &self.shards[self.hasher.hash_one(key) as usize % self.shards.len()]
    }

    /// Reads `key` with `f`; on a miss, loads it from the fallback as `V` and keeps it, under
    /// its shard's write lock. A key the fallback lacks reads as `None` and is not kept.
    pub fn get_with<R>(
        &self,
        key: &V::Key,
        f: impl FnOnce(&V) -> R,
    ) -> Result<Option<R>, store::Error> {
        let shard = self.shard(key);
        if let Some(value) = shard.read().unwrap().get(key) {
            return Ok(Some(f(value)));
        }
        let mut shard = shard.write().unwrap();
        // Another reader may have loaded it while this one waited for the lock.
        if let Some(value) = shard.get(key) {
            return Ok(Some(f(value)));
        }
        let Some(value) = V::load(&self.fallback, key)? else {
            return Ok(None);
        };
        let result = f(&value);
        shard.insert(key.clone(), value);
        Ok(Some(result))
    }

    /// Reads `key` with `f` from what the layer holds, loading nothing.
    pub fn held_with<R>(&self, key: &V::Key, f: impl FnOnce(&V) -> R) -> Option<R> {
        self.shard(key).read().unwrap().get(key).map(f)
    }

    /// Takes every entry out through `&mut`, without locks, leaving the layer empty.
    pub fn drain(&mut self) -> impl Iterator<Item = (V::Key, V)> + '_ {
        self.shards
            .iter_mut()
            .flat_map(|shard| shard.get_mut().unwrap().drain())
    }
}

/// A `Debug` that needs no bounds beyond the layer's own.
impl<DB, V: Loadable<DB>> Debug for Layer<DB, V> {
    /// Shows the shard count; the fallback and the entries have no useful `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer")
            .field("shards", &self.shards.len())
            .finish_non_exhaustive()
    }
}

/// Reads the fallback through the entries the layer holds, whatever they are: a slot `V` maps to
/// an entry reads through it, anything else as the fallback holds it.
impl<DB, V> DatabaseRef for Layer<DB, V>
where
    DB: DatabaseRef,
    DB::Error: Debug,
    V: Loadable<DB>,
    V::Key: Eq + Hash + Clone,
{
    type Error = store::Error;

    /// Reads the account.
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, store::Error> {
        self.fallback
            .basic_ref(address)
            .map_err(|error| store::Error::Database(format!("{error:?}")))
    }

    /// Reads the code.
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, store::Error> {
        self.fallback
            .code_by_hash_ref(code_hash)
            .map_err(|error| store::Error::Database(format!("{error:?}")))
    }

    /// Reads the slot through the entry `V` maps it to, loaded on its first read; a slot `V` maps
    /// to none, or whose entry the fallback lacks, as the fallback holds it.
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, store::Error> {
        let read = |key| {
            self.fallback
                .storage_ref(address, key)
                .map_err(|error| store::Error::Database(format!("{error:?}")))
        };
        let Some(key) = V::key(address, index) else {
            return read(index);
        };
        self.get_with(&key, |entry| V::read(entry, address, index, read))?
            .unwrap_or_else(|| read(index))
    }

    /// Reads the block hash.
    fn block_hash_ref(&self, number: u64) -> Result<B256, store::Error> {
        self.fallback
            .block_hash_ref(number)
            .map_err(|error| store::Error::Database(format!("{error:?}")))
    }
}
