//! `LocalMdbxCommitter`: commits accepted batches into the local MDBX.

use crate::store;
use std::collections::{BTreeMap, HashSet};

use alloy_evm::revm::{DatabaseRef, state::EvmState};
use alloy_primitives::B256;

use super::db::{LocalMdbxStore, encode};
use crate::crdt;
use crate::execution::CrdtSlot;
use crate::execution::evm::state::store::merge;
use crate::execution::evm::state::{StateDb, StateOverlay};
use crate::execution::workload::ID;
use crate::store::PhysicalStore;
use crate::store::persistent::{ByWeight, CacheKey, CacheVal, PersistentStore, load};
use crate::store::traits::Committer;

/// Commits accepted batches to MDBX, in parallel with the cache's committer, with the same buffer,
/// stage and flush; only the formats differ. Rejected batches are never written. The CRDT values a
/// commit reads are prefetched as batches are buffered.
#[derive(Debug)]
pub struct LocalMdbxCommitter<'a> {
    buffered: BTreeMap<u64, EvmState>,
    staged: Vec<(u64, EvmState)>,
    mdbx: &'a LocalMdbxStore,
    /// The prefetch buffer's capacity in weight.
    capacity: u64,
    /// The prefetch buffer's shard count.
    shards: usize,
    /// The block's prefetched CRDT values over MDBX; a value it lacks loads from MDBX.
    prefetched: PersistentStore<'a>,
}

/// Construction over a local MDBX.
impl<'a> LocalMdbxCommitter<'a> {
    /// Commits into `mdbx`, prefetching up to `capacity` in weight per block into `shards` shards.
    pub fn new(mdbx: &'a LocalMdbxStore, capacity: u64, shards: usize) -> Self {
        Self {
            buffered: BTreeMap::new(),
            staged: Vec::new(),
            mdbx,
            capacity,
            shards,
            prefetched: PersistentStore::new(
                capacity,
                shards,
                ByWeight,
                Default::default(),
                Some(mdbx),
            ),
        }
    }
}

/// Buffers, stages and flushes accepted batches into MDBX, prefetching the CRDT values a flush
/// reads as batches are buffered.
impl Committer<u64, EvmState> for LocalMdbxCommitter<'_> {
    /// Holds a batch's changes until it is accepted or rejected, and prefetches from MDBX the
    /// values of every CRDT slot it changed; a failed read is left to the commit.
    fn buffer(&mut self, batch: u64, changes: EvmState) {
        for (&owner, account) in &changes {
            for &key in account.storage.keys() {
                if crdt::KeyCodec::decode(key).is_some() {
                    let _ = self.prefetched.storage_ref(owner, key);
                }
            }
        }
        self.buffered.insert(batch, changes);
    }

    /// Keeps the accepted batches, in batch order, and drops the rest.
    fn stage(&mut self, accepted: Vec<u64>) -> Result<(), store::Error> {
        let accepted = accepted.into_iter().collect::<HashSet<_>>();
        for (batch, changes) in std::mem::take(&mut self.buffered) {
            if accepted.contains(&batch) {
                self.staged.push((batch, changes));
            }
        }
        Ok(())
    }

    /// Merges the staged batches, applies their CRDT deltas to MDBX's committed values, read from
    /// the prefetched ones first, and writes the result in the compact format with its hashed state
    /// and trie; returns the state root. The prefetched values are then dropped for the next block.
    fn flush(&mut self) -> Result<Option<B256>, store::Error> {
        let mut crdt = CrdtSlot::default();
        let mut merged = EvmState::default();
        for (batch, changes) in std::mem::take(&mut self.staged) {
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
        for (owner, sets, scalars) in crdt.drain() {
            compacted.push((owner, CrdtSlot::compact(&mut db, owner, sets, scalars)?));
        }
        let mut list = db.into_inner();
        for (owner, slots) in compacted {
            if let Some(account) = list.get_mut(&owner) {
                account.storage.extend(slots);
            }
        }
        let root = self.mdbx.write(&encode(&list).collect::<Vec<_>>())?;
        self.prefetched = PersistentStore::new(
            self.capacity,
            self.shards,
            ByWeight,
            Default::default(),
            Some(self.mdbx),
        );
        Ok(Some(root))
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
