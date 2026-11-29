//! The Merkle trie over MDBX's hashed state: reth computes the state root in parallel from the
//! hashed tables and the stored trie nodes, and the nodes it changed are written back.

use crate::store;
use std::sync::Arc;

use alloy_primitives::B256;
use reth_db::{
    Database, DatabaseEnv, DatabaseError,
    cursor::{DbCursorRO, DbCursorRW},
    tables::{AccountsTrie, HashedAccounts, HashedStorages, StoragesTrie},
    transaction::{DbTx, DbTxMut},
};
use reth_provider::{DatabaseProviderROFactory, ProviderError};
use reth_trie::{
    HashedPostState, StoredNibbles, hashed_cursor::HashedCursorFactory,
    trie_cursor::TrieCursorFactory,
};
use reth_trie_db::{
    DatabaseAccountTrieCursor, DatabaseHashedAccountCursor, DatabaseHashedCursorFactory,
    DatabaseHashedStorageCursor, DatabaseStorageTrieCursor, DatabaseTrieCursorFactory,
};
use reth_trie_parallel::root::ParallelStateRoot;

use super::db::{LocalMdbxStore, database_error};

/// MDBX's read transaction.
type Tx = <DatabaseEnv as Database>::TX;

/// Opens the read transactions `ParallelStateRoot` computes the root through, one per task.
#[derive(Clone, Debug)]
struct TrieReaderFactory(Arc<DatabaseEnv>);

/// One read transaction serving the trie and hashed-state cursors.
struct TrieReader(Tx);

/// Hands `ParallelStateRoot` a fresh read transaction for each of its tasks.
impl DatabaseProviderROFactory for TrieReaderFactory {
    type Provider = TrieReader;

    /// Opens a read transaction.
    fn database_provider_ro(&self) -> Result<TrieReader, ProviderError> {
        Ok(TrieReader(self.0.tx()?))
    }
}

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

/// Keeps MDBX's Merkle trie in step with its hashed state.
impl LocalMdbxStore {
    /// Computes the state root from the committed hashed state, recomputing only the parts of the
    /// trie `hashed` changed, then writes the changed nodes in a second transaction; returns the
    /// root.
    pub(super) fn update_trie(&self, hashed: &HashedPostState) -> Result<B256, store::Error> {
        let (root, updates) = ParallelStateRoot::new(
            TrieReaderFactory(self.db.clone()),
            hashed.construct_prefix_sets().freeze(),
        )
        .incremental_root_with_updates()
        .map_err(|error| store::Error::Database(error.to_string()))?;
        let updates = updates.into_sorted();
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
        Ok(root)
    }
}

#[cfg(test)]
#[path = "tests/trie.rs"]
mod tests;
