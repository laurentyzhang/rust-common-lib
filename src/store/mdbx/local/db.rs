//! `LocalMdbxStore`: EVM state in MDBX through reth's tables and codec. Writes go into the plain
//! and hashed tables and the trie; reads come from the plain tables.

use crate::store;
use std::path::Path;

use alloy_evm::revm::{
    DatabaseRef,
    primitives::KECCAK_EMPTY,
    state::{AccountInfo, Bytecode, EvmState},
};
use alloy_primitives::{Address, B256, U256, keccak256};
use reth_db::{
    Database,
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW},
    init_db,
    mdbx::DatabaseArguments,
    tables::{
        Bytecodes, CanonicalHeaders, HashedAccounts, HashedStorages, PlainAccountState,
        PlainStorageState,
    },
    transaction::{DbTx, DbTxMut},
};
use reth_primitives_traits::{Account as RethAccount, Bytecode as RethBytecode, StorageEntry};
use reth_trie::{HashedPostState, HashedStorage, updates::TrieUpdatesSorted};

use super::trie::Revealed;

/// EVM state in MDBX, in reth's tables and codec, with its hashed state and Merkle trie; the cache
/// loads its misses from it.
#[derive(Debug)]
pub struct LocalMdbxStore {
    /// The environment holding reth's tables.
    pub(super) db: reth_db::DatabaseEnv,
}

/// Opening MDBX, and writing committed changes into its plain and hashed tables and trie.
impl LocalMdbxStore {
    /// Opens, or creates, the database at `path` with reth's tables.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, store::Error> {
        let db = init_db(path, DatabaseArguments::default())
            .map_err(|error| store::Error::Database(error.to_string()))?;
        Ok(Self { db })
    }

    /// Opens, or creates, a test database at `path` with a small map.
    ///
    /// Why tests need it: `open` keeps reth's defaults, which reserve up to 8 TiB of address space
    /// per database and grow its file 4 GiB at a time. Tests run in parallel, each with its own
    /// database, so on Windows those reservations exhaust the system's resources and opening fails
    /// with error 1450, at random. A test writes only kilobytes, so a 256 MiB map grown 4 MiB at a
    /// time is plenty and lets every test hold its database at once. Production keeps `open`.
    #[cfg(test)]
    pub(crate) fn open_for_test(path: impl AsRef<Path>) -> Result<Self, store::Error> {
        let arguments = DatabaseArguments::default()
            // At most 256 MiB, instead of 8 TiB.
            .with_geometry_max_size(Some(256 << 20))
            // Grown 4 MiB at a time, instead of 4 GiB.
            .with_growth_step(Some(4 << 20));
        let db =
            init_db(path, arguments).map_err(|error| store::Error::Database(error.to_string()))?;
        Ok(Self { db })
    }

    /// Computes, writing nothing, the state root `staged` leads to and the trie nodes it changes,
    /// through `revealed`, the block's sparse trie; returns the root and what `write` writes.
    pub(super) fn prepare(
        &self,
        staged: Vec<Staged>,
        revealed: &mut Revealed,
    ) -> Result<(B256, Prepared), store::Error> {
        let mut hashed = HashedPostState::default();
        for account in &staged {
            let hashed_address = keccak256(account.address);
            let storage = hashed
                .storages
                .entry(hashed_address)
                .or_insert_with(|| HashedStorage::new(account.wipe));
            hashed.accounts.insert(hashed_address, account.account);
            // A removed account's slots go with it.
            if account.account.is_some() {
                for entry in &account.slots {
                    storage.storage.insert(keccak256(entry.key), entry.value);
                }
            }
        }
        let (root, updates) = self.state_root(&hashed, revealed)?;
        Ok((root, Prepared { staged, updates }))
    }

    /// Writes the prepared state and its hashed state in one transaction, then the trie nodes in a
    /// second.
    pub(super) fn write(&self, prepared: &Prepared) -> Result<(), store::Error> {
        let tx = self.db.tx_mut().map_err(database_error)?;
        {
            let mut slots = tx
                .cursor_dup_write::<PlainStorageState>()
                .map_err(database_error)?;
            let mut hashed_slots = tx
                .cursor_dup_write::<HashedStorages>()
                .map_err(database_error)?;
            for account in &prepared.staged {
                let address = account.address;
                let hashed_address = keccak256(address);
                if account.wipe && slots.seek_exact(address).map_err(database_error)?.is_some() {
                    slots.delete_current_duplicates().map_err(database_error)?;
                }
                if account.wipe
                    && hashed_slots
                        .seek_exact(hashed_address)
                        .map_err(database_error)?
                        .is_some()
                {
                    hashed_slots
                        .delete_current_duplicates()
                        .map_err(database_error)?;
                }
                let Some(info) = account.account else {
                    tx.delete::<PlainAccountState>(address, None)
                        .map_err(database_error)?;
                    tx.delete::<HashedAccounts>(hashed_address, None)
                        .map_err(database_error)?;
                    continue;
                };
                tx.put::<PlainAccountState>(address, info)
                    .map_err(database_error)?;
                tx.put::<HashedAccounts>(hashed_address, info)
                    .map_err(database_error)?;
                if let Some((hash, code)) = &account.code {
                    tx.put::<Bytecodes>(*hash, code.clone())
                        .map_err(database_error)?;
                }
                for entry in &account.slots {
                    // A DupSort value is replaced by deleting the old entry first.
                    if slots
                        .seek_by_key_subkey(address, entry.key)
                        .map_err(database_error)?
                        .is_some_and(|stored| stored.key == entry.key)
                    {
                        slots.delete_current().map_err(database_error)?;
                    }
                    if !entry.value.is_zero() {
                        slots.upsert(address, entry).map_err(database_error)?;
                    }
                    // The same slot under its hashed key, for the trie.
                    let hashed_entry = StorageEntry {
                        key: keccak256(entry.key),
                        value: entry.value,
                    };
                    if hashed_slots
                        .seek_by_key_subkey(hashed_address, hashed_entry.key)
                        .map_err(database_error)?
                        .is_some_and(|stored| stored.key == hashed_entry.key)
                    {
                        hashed_slots.delete_current().map_err(database_error)?;
                    }
                    if !entry.value.is_zero() {
                        hashed_slots
                            .upsert(hashed_address, &hashed_entry)
                            .map_err(database_error)?;
                    }
                }
            }
        }
        tx.commit().map_err(database_error)?;
        self.write_trie(&prepared.updates)
    }
}

/// A block's changes in reth's types, with the trie nodes they change: what `prepare` computed for
/// `write`.
#[derive(Debug)]
pub(super) struct Prepared {
    staged: Vec<Staged>,
    updates: TrieUpdatesSorted,
}

/// One account's changes in reth's types, staged for MDBX.
#[derive(Debug)]
pub struct Staged {
    pub(super) address: Address,
    /// Created or self-destructed: its stored slots are deleted first.
    pub(super) wipe: bool,
    /// `None` removes the account.
    pub(super) account: Option<RethAccount>,
    pub(super) code: Option<(B256, RethBytecode)>,
    /// A zero value deletes the slot.
    pub(super) slots: Vec<StorageEntry>,
}

/// Encodes `state`, already in the compact format, into reth's types. A destroyed account, or a
/// touched one left empty, is deleted with its slots.
pub(super) fn encode(state: &EvmState) -> impl Iterator<Item = Staged> + '_ {
    state.iter().map(|(&address, account)| {
        let info = &account.info;
        let has_code = info.code_hash != KECCAK_EMPTY;
        // EIP-161: a touched empty account is absent, so it is deleted as a destroyed one is.
        let deleted = account.is_selfdestructed() || (account.is_touched() && account.is_empty());
        Staged {
            address,
            wipe: account.is_created() || deleted,
            account: (!deleted).then(|| RethAccount {
                nonce: info.nonce,
                balance: info.balance,
                bytecode_hash: has_code.then_some(info.code_hash),
            }),
            code: info
                .code
                .as_ref()
                .filter(|_| has_code)
                .map(|code| (info.code_hash, RethBytecode::new_raw(code.original_bytes()))),
            slots: account
                .storage
                .iter()
                .map(|(key, slot)| StorageEntry {
                    key: B256::from(key.to_be_bytes()),
                    value: slot.present_value,
                })
                .collect(),
        }
    })
}

/// Serves reads straight from MDBX's plain tables, in the compact format.
impl DatabaseRef for LocalMdbxStore {
    type Error = store::Error;

    /// Reads the account from `PlainAccountState`; its code is loaded by hash when needed.
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, store::Error> {
        let tx = self.db.tx().map_err(database_error)?;
        let account = tx
            .get::<PlainAccountState>(address)
            .map_err(database_error)?;
        Ok(account.map(|account| AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: account.bytecode_hash.unwrap_or(KECCAK_EMPTY),
            account_id: None,
            code: None,
        }))
    }

    /// Reads the code from `Bytecodes`; missing code reads as empty.
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, store::Error> {
        let tx = self.db.tx().map_err(database_error)?;
        let code = tx.get::<Bytecodes>(code_hash).map_err(database_error)?;
        Ok(code.map_or_else(Bytecode::default, |code| {
            Bytecode::new_raw(code.0.original_bytes())
        }))
    }

    /// Reads the slot from `PlainStorageState`; a missing slot reads as zero.
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, store::Error> {
        let key = B256::from(index.to_be_bytes());
        let tx = self.db.tx().map_err(database_error)?;
        let entry = tx
            .cursor_dup_read::<PlainStorageState>()
            .map_err(database_error)?
            .seek_by_key_subkey(address, key)
            .map_err(database_error)?;
        Ok(entry
            .filter(|entry| entry.key == key)
            .map_or(U256::ZERO, |entry| entry.value))
    }

    /// Reads the block hash from `CanonicalHeaders`; a missing block reads as zero.
    fn block_hash_ref(&self, number: u64) -> Result<B256, store::Error> {
        let tx = self.db.tx().map_err(database_error)?;
        let hash = tx.get::<CanonicalHeaders>(number).map_err(database_error)?;
        Ok(hash.unwrap_or_default())
    }
}

/// Wraps a reth database error as a store error.
pub(super) fn database_error(error: reth_db::DatabaseError) -> store::Error {
    store::Error::Database(error.to_string())
}
