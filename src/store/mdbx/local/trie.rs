//! The Merkle trie over MDBX's hashed state: a parallel sparse trie reveals the paths a block
//! changes from the stored trie and hashed state, applies the changes and hashes them in memory for
//! the state root; the nodes it changed are written once consensus accepts the block.

use crate::store;

use alloy_primitives::{Address, B256, U256, keccak256};
use rayon::prelude::*;
use reth_db::{
    Database, DatabaseEnv, DatabaseError,
    cursor::{DbCursorRO, DbCursorRW},
    tables::{AccountsTrie, HashedAccounts, HashedStorages, StoragesTrie},
    transaction::{DbTx, DbTxMut},
};
use reth_trie::{
    HashedPostState, MultiProofTargets, Nibbles, StoredNibbles,
    hashed_cursor::HashedCursorFactory,
    proof::{Proof, ProofTrieNodeProviderFactory},
    trie_cursor::TrieCursorFactory,
    updates::TrieUpdatesSorted,
};
use reth_trie_db::{
    DatabaseAccountTrieCursor, DatabaseHashedAccountCursor, DatabaseHashedCursorFactory,
    DatabaseHashedStorageCursor, DatabaseStorageTrieCursor, DatabaseTrieCursorFactory,
};
use reth_trie_sparse::{
    SparseStateTrie, SparseTrie,
    errors::{SparseStateTrieResult, SparseTrieErrorKind},
    provider::TrieNodeProviderFactory,
};
use reth_trie_sparse_parallel::{ParallelSparseTrie, ParallelismThresholds};

use super::db::{LocalMdbxStore, database_error};

/// MDBX's read transaction.
type Tx = <DatabaseEnv as Database>::TX;

/// One read transaction serving the trie and hashed-state cursors.
struct TrieReader(Tx);

/// Serves the stored trie nodes through reth-trie-db's cursors.
impl TrieCursorFactory for TrieReader {
    type AccountTrieCursor<'a>
        = DatabaseAccountTrieCursor<<Tx as DbTx>::Cursor<AccountsTrie>>
    where
        Self: 'a;
    type StorageTrieCursor<'a>
        = DatabaseStorageTrieCursor<<Tx as DbTx>::DupCursor<StoragesTrie>>
    where
        Self: 'a;

    /// Opens a cursor over the account trie's nodes.
    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
        DatabaseTrieCursorFactory::new(&self.0).account_trie_cursor()
    }

    /// Opens a cursor over the nodes of `hashed_address`'s storage trie.
    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
        DatabaseTrieCursorFactory::new(&self.0).storage_trie_cursor(hashed_address)
    }
}

/// Serves the hashed accounts and slots through reth-trie-db's cursors.
impl HashedCursorFactory for TrieReader {
    type AccountCursor<'a>
        = DatabaseHashedAccountCursor<<Tx as DbTx>::Cursor<HashedAccounts>>
    where
        Self: 'a;
    type StorageCursor<'a>
        = DatabaseHashedStorageCursor<<Tx as DbTx>::DupCursor<HashedStorages>>
    where
        Self: 'a;

    /// Opens a cursor over the hashed accounts.
    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        DatabaseHashedCursorFactory::new(&self.0).hashed_account_cursor()
    }

    /// Opens a cursor over `hashed_address`'s hashed slots.
    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        DatabaseHashedCursorFactory::new(&self.0).hashed_storage_cursor(hashed_address)
    }
}

/// The block's sparse trie, kept from `buffer` to `flush`, with the proof targets already revealed
/// into it.
#[derive(Debug)]
pub(super) struct Revealed {
    trie: SparseStateTrie<ParallelSparseTrie, ParallelSparseTrie>,
    fetched: MultiProofTargets,
}

/// An empty trie, and revealing more of it.
impl Revealed {
    /// An empty trie with reth's benchmarked thresholds: below 100 revealed or updated nodes a
    /// trie works serially.
    pub(super) fn new() -> Self {
        let blank = SparseTrie::blind_from(
            ParallelSparseTrie::default().with_parallelism_thresholds(ParallelismThresholds {
                min_revealed_nodes: 100,
                min_updated_nodes: 100,
            }),
        );
        Self {
            trie: SparseStateTrie::new()
                .with_accounts_trie(blank.clone())
                .with_default_storage_trie(blank)
                .with_updates(true),
            fetched: MultiProofTargets::default(),
        }
    }

    /// Fetches the proofs of `targets` through `reader` and reveals them; with none, still reveals
    /// the root once, so an empty block yields the unchanged root.
    fn add(&mut self, reader: &TrieReader, targets: MultiProofTargets) -> Result<(), store::Error> {
        if targets.is_empty() && !self.fetched.is_empty() {
            return Ok(());
        }
        let proof = Proof::new(reader, reader)
            .with_branch_node_masks(true)
            .multiproof(targets.clone())
            .map_err(|error| store::Error::Database(error.to_string()))?;
        self.trie
            .reveal_multiproof(proof)
            .map_err(|error| store::Error::Database(error.to_string()))?;
        self.fetched.extend(targets);
        Ok(())
    }
}

/// Keeps MDBX's Merkle trie in step with its hashed state.
impl LocalMdbxStore {
    /// Reveals, from MDBX as it stands, the paths to each owner's account and the given slots
    /// that aren't revealed yet.
    pub(super) fn reveal<S: IntoIterator<Item = U256>>(
        &self,
        revealed: &mut Revealed,
        keys: impl IntoIterator<Item = (Address, S)>,
    ) -> Result<(), store::Error> {
        let mut targets = MultiProofTargets::default();
        for (owner, slots) in keys {
            targets.entry(keccak256(owner)).or_default().extend(
                slots
                    .into_iter()
                    .map(|slot| keccak256(slot.to_be_bytes::<32>())),
            );
        }
        targets.retain_difference(&revealed.fetched);
        if targets.is_empty() {
            return Ok(());
        }
        revealed.add(&TrieReader(self.db.tx().map_err(database_error)?), targets)
    }

    /// Computes, in memory, the state root after `hashed`: `revealed`, the block's sparse trie,
    /// reveals from MDBX the paths `hashed` touches that it lacks, applies `hashed` and hashes the
    /// result. Writes nothing; returns the root and the trie nodes `hashed` changes.
    pub(super) fn state_root(
        &self,
        hashed: &HashedPostState,
        revealed: &mut Revealed,
    ) -> Result<(B256, TrieUpdatesSorted), store::Error> {
        let reader = TrieReader(self.db.tx().map_err(database_error)?);
        // Loads the nodes a removal needs that the proofs left blinded.
        let provider = ProofTrieNodeProviderFactory::new(&reader, &reader);
        // Only the paths `buffer` didn't reveal yet.
        revealed.add(
            &reader,
            hashed.multi_proof_targets_difference(&revealed.fetched),
        )?;
        let trie = &mut revealed.trie;

        // Storage tries in parallel. Removals go last, so a branch isn't collapsed and rebuilt.
        let storages = hashed
            .storages
            .iter()
            .map(|(&address, storage)| (address, storage, trie.take_storage_trie(&address)))
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|(address, storage, storage_trie)| {
                let nodes = provider.storage_node_provider(address);
                let mut storage_trie = storage_trie.ok_or(SparseTrieErrorKind::Blind)?;
                if storage.wiped {
                    storage_trie.wipe()?;
                }
                for (slot, value) in &storage.storage {
                    if !value.is_zero() {
                        let value = alloy_rlp::encode_fixed_size(value).to_vec();
                        storage_trie.update_leaf(Nibbles::unpack(slot), value, &nodes)?;
                    }
                }
                for (slot, value) in &storage.storage {
                    if value.is_zero() {
                        storage_trie.remove_leaf(&Nibbles::unpack(slot), &nodes)?;
                    }
                }
                // Hashed here, in parallel; the account update reuses it.
                storage_trie.root();
                SparseStateTrieResult::Ok((address, storage_trie))
            })
            .collect::<SparseStateTrieResult<Vec<_>>>()
            .map_err(|error| store::Error::Database(error.to_string()))?;
        for (address, storage_trie) in storages {
            trie.insert_storage_trie(address, storage_trie);
        }

        // Accounts take their storage roots; empty ones are removed, last.
        let mut removed = Vec::new();
        for (&address, account) in &hashed.accounts {
            if !trie
                .update_account(address, account.unwrap_or_default(), &provider)
                .map_err(|error| store::Error::Database(error.to_string()))?
            {
                removed.push(address);
            }
        }
        for address in removed {
            trie.remove_account_leaf(&Nibbles::unpack(address), &provider)
                .map_err(|error| store::Error::Database(error.to_string()))?;
        }
        let (root, updates) = trie
            .root_with_updates(&provider)
            .map_err(|error| store::Error::Database(error.to_string()))?;
        Ok((root, updates.into_sorted()))
    }

    /// Writes the trie nodes `state_root` computed, in one transaction.
    pub(super) fn write_trie(&self, updates: &TrieUpdatesSorted) -> Result<(), store::Error> {
        let tx = self.db.tx_mut().map_err(database_error)?;
        {
            let mut accounts = tx.cursor_write::<AccountsTrie>().map_err(database_error)?;
            for (path, node) in updates.account_nodes_ref() {
                let path = StoredNibbles(*path);
                match node {
                    // The root node itself is not stored.
                    Some(_) if path.0.is_empty() => {}
                    Some(node) => accounts.upsert(path, node).map_err(database_error)?,
                    None => {
                        if accounts.seek_exact(path).map_err(database_error)?.is_some() {
                            accounts.delete_current().map_err(database_error)?;
                        }
                    }
                }
            }
            let mut storages = tx
                .cursor_dup_write::<StoragesTrie>()
                .map_err(database_error)?;
            for (hashed_address, nodes) in updates.storage_tries_ref() {
                let mut cursor = DatabaseStorageTrieCursor::new(storages, *hashed_address);
                cursor
                    .write_storage_trie_updates_sorted(nodes)
                    .map_err(database_error)?;
                storages = cursor.cursor;
            }
        }
        tx.commit().map_err(database_error)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/trie.rs"]
mod tests;
