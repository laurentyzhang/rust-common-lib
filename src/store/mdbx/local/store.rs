//! `LocalMdbxCommitter`: commits accepted batches into the local MDBX.

use crate::store;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;

use alloy_evm::revm::{DatabaseRef, state::EvmState};
use alloy_primitives::B256;

use super::db::{LocalMdbxStore, Prepared, encode};
use super::trie::Revealed;
use crate::execution::evm::state::store::merge;
use crate::execution::evm::state::{StateDb, StateOverlay};
use crate::execution::workload::ID;
use crate::store::persistent::{ByWeight, CacheKey, CacheVal, PersistentStore, load};
use crate::store::traits::{Committer, Foldable, PhysicalStore};

/// Commits a block to MDBX, in parallel with the cache's committer, with the same buffer, commit and
/// flush; only the formats differ: the slots `C` folds go in the compact format. The values `C`
/// folds and the trie paths a commit reads are prefetched as batches are buffered; nothing is
/// written before consensus accepts the block.
#[derive(Debug)]
pub struct LocalMdbxCommitter<C> {
    buffered: BTreeMap<u64, EvmState>,
    mdbx: Arc<LocalMdbxStore>,
    /// The prefetch buffer's capacity in weight.
    capacity: u64,
    /// The prefetch buffer's shard count.
    shards: usize,
    /// The block's prefetched values over MDBX; a value it lacks loads from MDBX.
    prefetched: PersistentStore,
    /// The block's sparse trie, with the paths the buffered batches change revealed.
    revealed: Revealed,
    /// What `commit` prepared for `flush` to write.
    prepared: Option<Prepared>,
    /// The type folding the changes, held as a type only.
    fold: PhantomData<C>,
}

/// Construction over a local MDBX.
impl<C> LocalMdbxCommitter<C> {
    /// Commits into `mdbx`, prefetching up to `capacity` in weight per block into `shards` shards.
    pub fn new(mdbx: Arc<LocalMdbxStore>, capacity: u64, shards: usize) -> Self {
        Self {
            buffered: BTreeMap::new(),
            prefetched: PersistentStore::new(
                capacity,
                shards,
                ByWeight,
                Default::default(),
                Some(mdbx.clone()),
            ),
            mdbx,
            capacity,
            shards,
            revealed: Revealed::new(),
            prepared: None,
            fold: PhantomData,
        }
    }
}

/// Buffers, prepares and flushes a block into MDBX, prefetching what the commit reads as batches
/// are buffered.
impl<C: Foldable> Committer<u64, EvmState> for LocalMdbxCommitter<C> {
    /// Holds a batch's changes; a later call for the same batch replaces them. Prefetches from MDBX
    /// the values of every slot `C` folds that they change and reveals the trie paths the commit
    /// will update; a failed read is left to the commit.
    fn buffer(&mut self, batch: u64, changes: EvmState) {
        for (&owner, account) in &changes {
            for &key in account.storage.keys() {
                if C::folds(key) {
                    let _ = self.prefetched.storage_ref(owner, key);
                }
            }
        }
        // The compact-format slots the folded changes write, as far as this batch alone shows them.
        let mut crdt = C::default();
        let mut compacted = Vec::new();
        let id = ID {
            block: batch,
            ..Default::default()
        };
        if let Ok(natives) = crdt.merge_delta_from(id, changes.clone()) {
            let mut db = StateDb::with_fallback(
                StateOverlay::new(natives, StateOverlay::copy_balance_nonce),
                Some(&self.prefetched),
            );
            for (owner, delta) in crdt.drain() {
                if let Ok(slots) = C::compact(&mut db, owner, delta) {
                    compacted.push((owner, slots.into_keys().collect::<Vec<_>>()));
                }
            }
        }
        // Every account's path, with its other slots and those folded slots.
        let native = changes.iter().map(|(&owner, account)| {
            let slots = account.storage.keys().copied();
            (
                owner,
                slots.filter(|&key| !C::folds(key)).collect::<Vec<_>>(),
            )
        });
        let _ = self
            .mdbx
            .reveal(&mut self.revealed, native.chain(compacted));
        self.buffered.insert(batch, changes);
    }

    /// A placeholder; ignores `accepted`.
    fn stage(&mut self, _accepted: Vec<u64>) -> Result<(), store::Error> {
        Ok(())
    }

    /// Merges the buffered batches, folds the changes `C` folds into MDBX's committed values, read
    /// from the prefetched ones first, encodes the result in the compact format and computes its
    /// state root and trie nodes in memory; writes nothing. Returns the root.
    fn commit(&mut self) -> Result<Option<B256>, store::Error> {
        let mut crdt = C::default();
        let mut merged = EvmState::default();
        for (batch, changes) in std::mem::take(&mut self.buffered) {
            let id = ID {
                block: batch,
                ..Default::default()
            };
            merge(&mut merged, crdt.merge_delta_from(id, changes)?);
        }
        let mut db = StateDb::with_fallback(
            StateOverlay::new(merged, StateOverlay::copy_balance_nonce),
            Some(&self.prefetched),
        );
        let mut compacted = Vec::new();
        for (owner, delta) in crdt.drain() {
            compacted.push((owner, C::compact(&mut db, owner, delta)?));
        }
        let mut list = db.into_inner();
        for (owner, slots) in compacted {
            if let Some(account) = list.get_mut(&owner) {
                account.storage.extend(slots);
            }
        }
        let (root, prepared) = self
            .mdbx
            .prepare(encode(&list).collect(), &mut self.revealed)?;
        self.prepared = Some(prepared);
        Ok(Some(root))
    }

    /// Writes what `commit` prepared when `accept`, or discards it; then drops the block's
    /// prefetched values and trie for the next block.
    fn flush(&mut self, accept: bool) -> Result<(), store::Error> {
        self.buffered.clear();
        self.revealed = Revealed::new();
        self.prefetched = PersistentStore::new(
            self.capacity,
            self.shards,
            ByWeight,
            Default::default(),
            Some(self.mdbx.clone()),
        );
        let prepared = self.prepared.take();
        if accept {
            self.mdbx
                .write(&prepared.ok_or_else(|| {
                    store::Error::Transition("flush(true) before commit".into())
                })?)?;
        }
        Ok(())
    }
}

/// Serves the cache's misses from MDBX, converted into the execution format.
impl PhysicalStore<CacheKey, CacheVal> for LocalMdbxStore {
    /// Loads the key from MDBX in the execution format.
    fn get(&self, key: &CacheKey) -> Result<Option<CacheVal>, store::Error> {
        load(self, key)
    }
}

#[cfg(test)]
#[path = "tests/local.rs"]
mod tests;
