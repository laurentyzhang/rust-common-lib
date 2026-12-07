//! `PersistentStore`, sharded quick_caches in front of a concurrency layer over a physical store.
//! Its defaults are the EVM form over MDBX, which keeps accounts, slots and whole Sets in the
//! execution format.
//!
//! Only MDBX keeps Sets compact; the cache and every layer above hold them expanded. A Set miss
//! expands as `CacheVal` loads it. The cache holds only committed values with no pending deltas, the
//! same data MDBX holds: `PhysicalStoreCacheCommitter` writes it in parallel with MDBX's
//! committer, from the same accepted batches.

use crate::store;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::hash::{BuildHasher, Hash};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use alloy_evm::revm::{
    DatabaseRef,
    primitives::KECCAK_EMPTY,
    state::{Account, AccountInfo, Bytecode, EvmState, EvmStorageSlot, TransactionId},
};
use alloy_primitives::map::{DefaultHashBuilder, HashMap};
use alloy_primitives::{Address, B256, U256};
use quick_cache::{Lifecycle, Weighter, unsync};
use rayon::prelude::*;

use crate::execution::evm::state::store::merge;
use crate::execution::evm::state::{StateDb, StateOverlay, store::OverlayRead};
use crate::execution::workload::ID;
use crate::execution::{CrdtSlot, FormatConverter, scalar, set};
use crate::store::traits::{Committer, PhysicalStore};
use crate::store::{SlotStore, concurrent};

/// An entry a concurrency layer holds, which loads itself from a fallback's format as the layer
/// misses it, and says which slots read through it.
pub trait Loadable<DB>: Sized {
    /// The keys the layer finds these entries by.
    type Key;

    /// Loads `key` from `fallback` in the layer's format; `None` when the fallback lacks it.
    fn load(fallback: &DB, key: &Self::Key) -> Result<Option<Self>, store::Error>;

    /// The entry slot `index` of `address` reads through; `None` reads the fallback as is.
    fn key(_address: Address, _index: U256) -> Option<Self::Key> {
        None
    }

    /// Reads slot `index` of `address` through `entry`, `read` reading the fallback; by default as
    /// the fallback holds it.
    fn read(
        _entry: &Self,
        _address: Address,
        index: U256,
        mut read: impl FnMut(U256) -> Result<U256, store::Error>,
    ) -> Result<U256, store::Error> {
        read(index)
    }
}

/// A cache split into shards, each a quick_cache, in front of a concurrency layer over an optional
/// physical store whose entries `V` converts as they load. Readers read the cache without locks;
/// a miss goes to the layer, which loads it once for all readers and keeps it until the next
/// flush merges it into the cache. Only a flush writes the cache, through `&mut`. Its defaults are
/// the persistent store execution reads: the cache over MDBX, one store to callers.
pub struct PersistentStore<
    K = CacheKey,
    V = CacheVal,
    We = ByWeight,
    L = unsync::DefaultLifecycle<K, V>,
> where
    V: Loadable<Option<Arc<dyn PhysicalStore<K, V>>>, Key = K>,
{
    /// The quick_caches; a key lives in the shard `index` picks.
    shards: Box<[unsync::Cache<K, V, We, quick_cache::DefaultHashBuilder, L>]>,
    /// Picks a key's shard.
    hasher: DefaultHashBuilder,
    /// The shards' eviction policy, kept for policy state shared across shards.
    lifecycle: L,
    /// The concurrency layer over the physical store, shared with its other owners: what readers
    /// loaded from it since the last flush.
    loaded: concurrent::Layer<Option<Arc<dyn PhysicalStore<K, V>>>, V>,
    /// Set while a commit reads only what the store holds; misses then load nothing.
    detached: AtomicBool,
}

/// Construction, reads with loading on a miss, and writes.
impl<K, V, We, L> PersistentStore<K, V, We, L>
where
    K: Eq + Hash + Clone,
    We: Weighter<K, V>,
    L: Lifecycle<K, V>,
    V: Loadable<Option<Arc<dyn PhysicalStore<K, V>>>, Key = K>,
{
    /// Creates a cache holding up to `capacity` in weight, split evenly over `shards` shards, and a
    /// layer of as many shards.
    pub fn new(
        capacity: u64,
        shards: usize,
        weighter: We,
        lifecycle: L,
        physical_store: Option<Arc<dyn PhysicalStore<K, V>>>,
    ) -> Self
    where
        We: Clone,
        L: Clone,
    {
        let per_shard = capacity.div_ceil(shards as u64).max(1);
        Self {
            shards: (0..shards)
                .map(|_| {
                    unsync::Cache::with(
                        per_shard as usize,
                        per_shard,
                        weighter.clone(),
                        Default::default(),
                        lifecycle.clone(),
                    )
                })
                .collect(),
            hasher: DefaultHashBuilder::default(),
            lifecycle,
            loaded: concurrent::Layer::new(physical_store, shards),
            detached: AtomicBool::new(false),
        }
    }

    /// Detaches the physical store, keeping the cached and loaded entries.
    pub fn into_cache(self) -> Self {
        Self {
            shards: self.shards,
            hasher: self.hasher,
            lifecycle: self.lifecycle,
            loaded: self.loaded.with_fallback(None),
            detached: AtomicBool::new(false),
        }
    }

    /// Attaches `physical_store` to the entries of `cache`.
    pub fn from_cache(cache: Self, physical_store: Option<Arc<dyn PhysicalStore<K, V>>>) -> Self {
        Self {
            shards: cache.shards,
            hasher: cache.hasher,
            lifecycle: cache.lifecycle,
            loaded: cache.loaded.with_fallback(physical_store),
            detached: AtomicBool::new(false),
        }
    }

    /// Returns the index of the shard holding `key`.
    fn index(&self, key: &K) -> usize {
        self.hasher.hash_one(key) as usize % self.shards.len()
    }

    /// Reads `key` with `f` from the cache, without locks; on a miss, from the layer, which loads
    /// it from the physical store as `V` once for all readers. A key the physical store lacks,
    /// or any miss while detached, reads as `None` and is not kept.
    pub fn get_with<R>(&self, key: &K, f: impl FnOnce(&V) -> R) -> Result<Option<R>, store::Error> {
        if let Some(value) = self.shards[self.index(key)].get(key) {
            return Ok(Some(f(value)));
        }
        if self.detached.load(Ordering::Relaxed) {
            return Ok(self.loaded.held_with(key, f));
        }
        self.loaded.get_with(key, f)
    }

    /// Reads `key` with `f` from what the cache or the layer holds, loading nothing.
    fn held_with<R>(&self, key: &K, f: impl FnOnce(&V) -> R) -> Option<R> {
        match self.shards[self.index(key)].get(key) {
            Some(value) => Some(f(value)),
            None => self.loaded.held_with(key, f),
        }
    }

    /// Writes `updates` through `&mut`, without locks, every shard in parallel: `merge` gets the
    /// cached value, if any, and returns what to insert for a missing key. Returns each shard's
    /// eviction record.
    pub fn flush(
        &mut self,
        updates: Vec<(K, V)>,
        merge: impl Fn(Option<&mut V>, V) -> Option<V> + Sync,
    ) -> Vec<L::RequestState>
    where
        K: Send,
        V: Send,
        We: Send,
        L: Send,
        L::RequestState: Send,
    {
        let mut batches: Vec<Vec<(K, V)>> = (0..self.shards.len()).map(|_| Vec::new()).collect();
        for (key, value) in updates {
            batches[self.index(&key)].push((key, value));
        }
        self.shards
            .par_iter_mut()
            .zip(batches)
            .map(|(shard, batch)| {
                let mut evicted = L::RequestState::default();
                for (key, value) in batch {
                    let inserted = match shard.get_mut(&key) {
                        Some(mut current) => merge(Some(&mut current), value),
                        None => merge(None, value),
                    };
                    if let Some(value) = inserted {
                        shard.insert_with_lifecycle(key, value, &mut evicted);
                    }
                }
                evicted
            })
            .collect()
    }

    /// Merges what the layer loaded into the cache and empties the layer for the next batch; the
    /// entries are the physical_store's, so they stay valid whatever consensus decides.
    pub fn promote(&mut self)
    where
        K: Send,
        V: Send,
        We: Send,
        L: Send,
        L::RequestState: Send,
    {
        let loaded = self.loaded.drain().collect();
        self.flush(loaded, |_, value| Some(value));
    }

    /// Drops `keys`, without locks.
    pub fn remove(&mut self, keys: &[K]) {
        for key in keys {
            let index = self.index(key);
            self.shards[index].remove(key);
        }
    }
}

/// A `Debug` that needs no bounds beyond the store's own.
impl<K, V, We, L> Debug for PersistentStore<K, V, We, L>
where
    V: Loadable<Option<Arc<dyn PhysicalStore<K, V>>>, Key = K>,
{
    /// Shows the shard count; the shards and the physical_store have no useful `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistentStore")
            .field("shards", &self.shards.len())
            .finish_non_exhaustive()
    }
}

/// A key of the EVM cache: an account's info, a plain slot, a whole Set, code, or a block hash.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CacheKey {
    /// An account's info, by address.
    Account(Address),
    /// A plain slot, by owner and slot key.
    Slot(Address, U256),
    /// A whole Set, by owner and Set id.
    Set(Address, [u8; 6]),
    /// Code, by its hash.
    Code(B256),
    /// A block hash, by block number.
    BlockHash(u64),
}

/// A value of the EVM cache.
#[derive(Clone, Debug)]
pub enum CacheVal {
    /// The account without its storage.
    Account(Account),
    /// A plain slot.
    Slot(EvmStorageSlot),
    /// Every slot of one Set, in the execution format.
    Set(HashMap<U256, EvmStorageSlot>),
    /// The code.
    Code(Bytecode),
    /// The block hash.
    BlockHash(B256),
}

/// Weighs the EVM cache's entries.
#[derive(Clone, Copy, Debug, Default)]
pub struct ByWeight;

/// Sizes Sets by their slots, so a large Set costs its share of the capacity.
impl Weighter<CacheKey, CacheVal> for ByWeight {
    /// One per slot of a Set, one for any other entry.
    fn weight(&self, _key: &CacheKey, value: &CacheVal) -> u64 {
        match value {
            CacheVal::Set(slots) => slots.len().max(1) as u64,
            _ => 1,
        }
    }
}

/// Splits execution-format changes into cache entries: accounts, plain slots, code, and the
/// changed slots of each Set.
pub(crate) fn entries(changes: EvmState) -> Vec<(CacheKey, CacheVal)> {
    let mut entries = Vec::new();
    let mut sets: HashMap<(Address, [u8; 6]), HashMap<U256, EvmStorageSlot>> = HashMap::default();
    for (address, mut account) in changes {
        for (key, slot) in std::mem::take(&mut account.storage) {
            match set::KeyCodec::decode(key) {
                Some((set, ..)) => {
                    sets.entry((address, set)).or_default().insert(key, slot);
                }
                None => entries.push((CacheKey::Slot(address, key), CacheVal::Slot(slot))),
            }
        }
        let info = &account.info;
        if let Some(code) = info.code.clone().filter(|_| info.code_hash != KECCAK_EMPTY) {
            entries.push((CacheKey::Code(info.code_hash), CacheVal::Code(code)));
        }
        entries.push((CacheKey::Account(address), CacheVal::Account(account)));
    }
    for ((address, set), slots) in sets {
        entries.push((CacheKey::Set(address, set), CacheVal::Set(slots)));
    }
    entries
}

/// Writes committed changes into the cache.
impl PersistentStore {
    /// Writes `entries` into what the cache holds: an entry it doesn't hold is skipped, as it loads
    /// from MDBX on its next read. A Set takes the changed slots, an empty one leaving it; any other
    /// entry is replaced.
    pub fn write(&mut self, entries: Vec<(CacheKey, CacheVal)>) -> Result<(), store::Error> {
        self.flush(entries, |current, new| {
            match (current, new) {
                (Some(CacheVal::Set(slots)), CacheVal::Set(new)) => {
                    for (key, slot) in new {
                        match slot.present_value.is_zero() {
                            true => slots.remove(&key),
                            false => slots.insert(key, slot),
                        };
                    }
                }
                (Some(current), new) => *current = new,
                (None, _) => {}
            }
            None
        });
        Ok(())
    }
}

/// Commits a block into the cache in front of MDBX, in parallel with MDBX's committer, with the
/// same buffer, commit and flush: native values as they are, CRDT values with their deltas applied
/// and Sets reindexed. Nothing is written before consensus accepts the block. A value the cache
/// doesn't hold is skipped; it loads from MDBX on its next read. Execution reads the cache through
/// `reader` between flushes; a flush needs the only handle on it.
#[derive(Debug)]
pub struct PhysicalStoreCacheCommitter {
    buffered: BTreeMap<u64, EvmState>,
    cache: Arc<PersistentStore>,
    /// What `commit` prepared: the entries to write and the accounts to drop.
    prepared: Option<(Vec<(CacheKey, CacheVal)>, Vec<CacheKey>)>,
}

/// Construction over a shared cache.
impl PhysicalStoreCacheCommitter {
    /// Commits into `cache`.
    pub fn new(cache: Arc<PersistentStore>) -> Self {
        Self {
            buffered: BTreeMap::new(),
            cache,
            prepared: None,
        }
    }
}

/// Buffers, prepares and flushes a block into the cache.
impl Committer<u64, EvmState> for PhysicalStoreCacheCommitter {
    /// Holds a batch's changes; a later call for the same batch replaces them.
    fn buffer(&mut self, batch: u64, changes: EvmState) {
        self.buffered.insert(batch, changes);
    }

    /// A placeholder; ignores `accepted`.
    fn stage(&mut self, _accepted: Vec<u64>) -> Result<(), store::Error> {
        Ok(())
    }

    /// Merges the buffered batches and applies their CRDT deltas to the values the cache holds,
    /// keeping the entries to write; writes nothing. An account the batches created, destroyed or
    /// left empty is to be dropped, so it loads again from MDBX without the batches' status, as
    /// MDBX deletes an empty one. The cache keeps no trie, so it returns no root.
    fn commit(&mut self) -> Result<Option<B256>, store::Error> {
        let mut crdt = CrdtSlot::default();
        let mut merged = EvmState::default();
        for (batch, changes) in std::mem::take(&mut self.buffered) {
            let id = ID {
                block: batch,
                ..Default::default()
            };
            merge(&mut merged, crdt.merge_delta_from(id, changes)?);
        }
        // Detached from MDBX, which takes this commit in parallel, reads see only what the cache holds.
        self.cache.detached.store(true, Ordering::Relaxed);
        let mut db = StateDb::with_fallback(
            StateOverlay::new(merged, StateOverlay::copy_balance_nonce),
            Some(&*self.cache),
        );
        let reindexed = crdt
            .drain()
            .into_iter()
            .map(|(owner, sets, scalars)| {
                Ok((owner, CrdtSlot::reindex(&mut db, owner, sets, scalars)?))
            })
            .collect::<Result<Vec<_>, store::Error>>();
        let mut merged = db.into_inner();
        self.cache.detached.store(false, Ordering::Relaxed);
        for (owner, slots) in reindexed? {
            if let Some(account) = merged.get_mut(&owner) {
                account.storage.extend(slots);
            }
        }
        let wiped: Vec<CacheKey> = merged
            .iter()
            .filter(|(_, account)| {
                account.is_created()
                    || account.is_selfdestructed()
                    || (account.is_touched() && account.is_empty())
            })
            .map(|(&address, _)| CacheKey::Account(address))
            .collect();
        self.prepared = Some((entries(merged), wiped));
        Ok(None)
    }

    /// Merges what execution loaded into the cache, then writes the prepared entries and drops the
    /// prepared accounts when `accept`, or discards them. Fails while a reader still holds the
    /// cache.
    fn flush(&mut self, accept: bool) -> Result<(), store::Error> {
        self.buffered.clear();
        let prepared = self.prepared.take();
        let cache = Arc::get_mut(&mut self.cache).ok_or_else(|| {
            store::Error::Transition("a reader still holds the cache at flush".into())
        })?;
        cache.promote();
        if accept {
            let (entries, wiped) = prepared
                .ok_or_else(|| store::Error::Transition("flush(true) before commit".into()))?;
            cache.write(entries)?;
            cache.remove(&wiped);
        }
        Ok(())
    }

    /// Shares the cache with execution until the next flush.
    fn reader(&self) -> Option<Arc<PersistentStore>> {
        Some(self.cache.clone())
    }
}

/// Serves the EVM's reads, so the persistent store is the block state's physical_store.
impl DatabaseRef for PersistentStore {
    type Error = store::Error;

    /// Reads the account unless it is absent or removed.
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, store::Error> {
        let info = self.get_with(&CacheKey::Account(address), |value| match value {
            CacheVal::Account(account)
                if !(account.is_selfdestructed()
                    || (account.is_loaded_as_not_existing() && !account.is_created())) =>
            {
                Some(account.info.clone())
            }
            _ => None,
        })?;
        Ok(info.flatten())
    }

    /// Reads the code by its hash; missing code reads as empty.
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, store::Error> {
        let code = self.get_with(&CacheKey::Code(code_hash), |value| match value {
            CacheVal::Code(code) => code.clone(),
            _ => Bytecode::default(),
        })?;
        Ok(code.unwrap_or_default())
    }

    /// Reads the slot: a removed account's slots read as zero, a created one's from what the store
    /// holds only. A Set's slot reads from the whole Set. A scalar's delta reads as zero without being
    /// loaded or kept, as the persistent store holds no deltas.
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, store::Error> {
        if scalar::KeyCodec::is_delta(index) {
            return Ok(U256::ZERO);
        }
        let status = self.get_with(&CacheKey::Account(address), |value| match value {
            CacheVal::Account(account) => (
                account.is_selfdestructed()
                    || (account.is_loaded_as_not_existing() && !account.is_created()),
                account.is_created(),
            ),
            _ => (false, false),
        })?;
        let (removed, created) = status.unwrap_or_default();
        if removed {
            return Ok(U256::ZERO);
        }
        let key = match set::KeyCodec::decode(index) {
            Some((set, ..)) => CacheKey::Set(address, set),
            None => CacheKey::Slot(address, index),
        };
        let read = |value: &CacheVal| match value {
            CacheVal::Set(slots) => slots.get(&index).map(|slot| slot.present_value),
            CacheVal::Slot(slot) => Some(slot.present_value),
            _ => None,
        };
        let value = match created {
            true => self.held_with(&key, read).flatten(),
            false => self.get_with(&key, read)?.flatten(),
        };
        Ok(value.unwrap_or_default())
    }

    /// Reads the block hash.
    fn block_hash_ref(&self, number: u64) -> Result<B256, store::Error> {
        let hash = self.get_with(&CacheKey::BlockHash(number), |value| match value {
            CacheVal::BlockHash(hash) => *hash,
            _ => B256::ZERO,
        })?;
        Ok(hash.unwrap_or_default())
    }
}

/// Loads the persistent store's entries from MDBX's format: Sets are expanded from the store's
/// list into the indexed format, any other key read as is.
impl<DB: PhysicalStore<CacheKey, CacheVal>> Loadable<DB> for CacheVal {
    type Key = CacheKey;

    /// Loads `key`, expanding a Set from its list.
    fn load(physical_store: &DB, key: &CacheKey) -> Result<Option<CacheVal>, store::Error> {
        let CacheKey::Set(owner, set) = *key else {
            return physical_store.get(key);
        };
        let mut expanding = Expanding {
            physical_store,
            slots: HashMap::default(),
        };
        set::Converter::expand(&mut expanding, owner, set::KeyCodec::length(set))?;
        Ok(Some(CacheVal::Set(expanding.slots)))
    }
}

/// Expands one Set from the store's list into a map, which keeps only the converted slots.
pub(crate) struct Expanding<'a> {
    /// The store the list is read from.
    pub(crate) physical_store: &'a dyn PhysicalStore<CacheKey, CacheVal>,
    /// The Set's slots, which become its cache entry.
    pub(crate) slots: HashMap<U256, EvmStorageSlot>,
}

/// The slot access `Converter::expand` runs on.
impl SlotStore for Expanding<'_> {
    type Error = store::Error;

    /// Reads the slot from the map, or as a plain slot from the store.
    fn read(&mut self, owner: Address, key: U256) -> Result<U256, store::Error> {
        if let Some(slot) = self.slots.get(&key) {
            return Ok(slot.present_value);
        }
        Ok(
            match self.physical_store.get(&CacheKey::Slot(owner, key))? {
                Some(CacheVal::Slot(slot)) => slot.present_value,
                _ => U256::ZERO,
            },
        )
    }

    /// Writes the converted slot into the map.
    fn write(&mut self, _owner: Address, key: U256, value: U256) -> Result<(), store::Error> {
        self.slots.entry(key).or_default().present_value = value;
        Ok(())
    }
}

/// Lets a `StateDb` serve as the persistent store's physical_store, as in tests.
impl<DB, Store> PhysicalStore<CacheKey, CacheVal> for StateDb<DB, Store>
where
    DB: DatabaseRef + Send + Sync,
    DB::Error: Debug,
    Store: OverlayRead + Send + Sync,
{
    /// Loads the key from this state.
    fn get(&self, key: &CacheKey) -> Result<Option<CacheVal>, store::Error> {
        load(self, key)
    }
}

/// Loads a plain key from `db`. A store holds no Set entries: the cache expands Sets itself.
pub(crate) fn load<DB: DatabaseRef>(
    db: &DB,
    key: &CacheKey,
) -> Result<Option<CacheVal>, store::Error>
where
    DB::Error: Debug,
{
    let error = |error: DB::Error| store::Error::Database(format!("{error:?}"));
    Ok(match *key {
        CacheKey::Account(address) => db
            .basic_ref(address)
            .map_err(error)?
            .map(|info| CacheVal::Account(Account::from(info))),
        CacheKey::Slot(address, key) => {
            let value = db.storage_ref(address, key).map_err(error)?;
            Some(CacheVal::Slot(EvmStorageSlot::new(
                value,
                TransactionId::ZERO,
            )))
        }
        CacheKey::Set(..) => None,
        CacheKey::Code(hash) => Some(CacheVal::Code(db.code_by_hash_ref(hash).map_err(error)?)),
        CacheKey::BlockHash(number) => Some(CacheVal::BlockHash(
            db.block_hash_ref(number).map_err(error)?,
        )),
    })
}

#[cfg(test)]
#[path = "tests/persistent.rs"]
mod tests;
