//! The concurrency layer: entries loaded once from a fallback, on first read, and shared by parallel
//! readers.

use alloy_primitives::map::{DefaultHashBuilder, HashMap};
use std::fmt::Debug;
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;
use std::sync::RwLock;

use crate::store;
use crate::store::persistent::LoadConverter;

/// A layer over `fallback` holding what `C` loaded from it, split into shards, each a map behind
/// its own lock: a hit takes its shard's read lock, a miss its write lock, so only one reader loads
/// a key.
pub struct Layer<DB, C, K, V> {
    /// Where misses load from.
    fallback: DB,
    /// The maps; a key lives in the shard its hash picks.
    shards: Box<[RwLock<HashMap<K, V>>]>,
    /// Picks a key's shard.
    hasher: DefaultHashBuilder,
    /// The fallback-to-layer conversion, fixed by the type.
    converter: PhantomData<C>,
}

/// Construction, reads that load on a miss, and draining.
impl<DB, C, K: Eq + Hash + Clone, V> Layer<DB, C, K, V> {
    /// Creates an empty layer of `shards` shards over `fallback`.
    pub fn new(fallback: DB, shards: usize) -> Self {
        Self {
            fallback,
            shards: (0..shards)
                .map(|_| RwLock::new(HashMap::default()))
                .collect(),
            hasher: DefaultHashBuilder::default(),
            converter: PhantomData,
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
    fn shard(&self, key: &K) -> &RwLock<HashMap<K, V>> {
        &self.shards[self.hasher.hash_one(key) as usize % self.shards.len()]
    }

    /// Reads `key` with `f`; on a miss, loads it from the fallback through `C` and keeps it, under
    /// its shard's write lock. A key the fallback lacks reads as `None` and is not kept.
    pub fn get_with<R>(&self, key: &K, f: impl FnOnce(&V) -> R) -> Result<Option<R>, store::Error>
    where
        C: LoadConverter<DB, K, V>,
    {
        let shard = self.shard(key);
        if let Some(value) = shard.read().unwrap().get(key) {
            return Ok(Some(f(value)));
        }
        let mut shard = shard.write().unwrap();
        // Another reader may have loaded it while this one waited for the lock.
        if let Some(value) = shard.get(key) {
            return Ok(Some(f(value)));
        }
        let Some(value) = C::load(&self.fallback, key)? else {
            return Ok(None);
        };
        let result = f(&value);
        shard.insert(key.clone(), value);
        Ok(Some(result))
    }

    /// Reads `key` with `f` from what the layer holds, loading nothing.
    pub fn held_with<R>(&self, key: &K, f: impl FnOnce(&V) -> R) -> Option<R> {
        self.shard(key).read().unwrap().get(key).map(f)
    }

    /// Takes every entry out through `&mut`, without locks, leaving the layer empty.
    pub fn drain(&mut self) -> impl Iterator<Item = (K, V)> + '_ {
        self.shards
            .iter_mut()
            .flat_map(|shard| shard.get_mut().unwrap().drain())
    }
}

/// A `Debug` that needs no bounds on the parameters.
impl<DB, C, K, V> Debug for Layer<DB, C, K, V> {
    /// Shows the shard count; the fallback and the entries have no useful `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer")
            .field("shards", &self.shards.len())
            .finish_non_exhaustive()
    }
}
