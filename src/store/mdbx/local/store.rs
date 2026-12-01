//! `LocalMdbxCommitter`: commits accepted batches into the local MDBX.

use crate::store;
use std::collections::BTreeMap;
use std::sync::Arc;

use alloy_evm::revm::{DatabaseRef, state::EvmState};
use alloy_primitives::B256;

use super::db::{LocalMdbxStore, Prepared, encode};
use super::trie::Revealed;
use crate::crdt;
use crate::execution::CrdtSlot;
use crate::execution::evm::state::store::merge;
use crate::execution::evm::state::{StateDb, StateOverlay};
use crate::execution::workload::ID;
use crate::store::PhysicalStore;
use crate::store::persistent::{ByWeight, CacheKey, CacheVal, PersistentStore, load};
use crate::store::traits::Committer;

/// Commits a block to MDBX, in parallel with the cache's committer, with the same buffer, commit and
/// flush; only the formats differ. The CRDT values and trie paths a commit reads are prefetched as
/// batches are buffered; nothing is written before consensus accepts the block.
#[derive(Debug)]
pub struct LocalMdbxCommitter {
    buffered: BTreeMap<u64, EvmState>,
    mdbx: Arc<LocalMdbxStore>,
    /// The prefetch buffer's capacity in weight.
    capacity: u64,
    /// The prefetch buffer's shard count.
    shards: usize,
    /// The block's prefetched CRDT values over MDBX; a value it lacks loads from MDBX.
    prefetched: PersistentStore,
    /// The block's sparse trie, with the paths the buffered batches change revealed.
    revealed: Revealed,
    /// What `commit` prepared for `flush` to write.
    prepared: Option<Prepared>,
}

/// Construction over a local MDBX.
impl LocalMdbxCommitter {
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
        }
    }
}

/// Buffers, prepares and flushes a block into MDBX, prefetching what the commit reads as batches
/// are buffered.
impl Committer<u64, EvmState> for LocalMdbxCommitter {
    /// Holds a batch's changes; a later call for the same batch replaces them. Prefetches from MDBX
    /// the values of every CRDT slot they change and reveals the trie paths the commit will update;
    /// a failed read is left to the commit.
    fn buffer(&mut self, batch: u64, changes: EvmState) {
        for (&owner, account) in &changes {
            for &key in account.storage.keys() {
                if crdt::KeyCodec::decode(key).is_some() {
                    let _ = self.prefetched.storage_ref(owner, key);
                }
            }
        }
        // The compact-format slots the CRDT changes write, as far as this batch alone shows them.
        let mut crdt = CrdtSlot::default();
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
            for (owner, sets, scalars) in crdt.drain() {
                if let Ok(slots) = CrdtSlot::compact(&mut db, owner, sets, scalars) {
                    compacted.push((owner, slots.into_keys().collect::<Vec<_>>()));
                }
            }
        }
        // Every account's path, with its native slots and those CRDT slots.
        let native = changes.iter().map(|(&owner, account)| {
            let slots = account.storage.keys().copied();
            (
                owner,
                slots
                    .filter(|&key| crdt::KeyCodec::decode(key).is_none())
                    .collect::<Vec<_>>(),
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

    /// Merges the buffered batches, applies their CRDT deltas to MDBX's committed values, read from
    /// the prefetched ones first, encodes the result in the compact format and computes its state
    /// root and trie nodes in memory; writes nothing. Returns the root.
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
