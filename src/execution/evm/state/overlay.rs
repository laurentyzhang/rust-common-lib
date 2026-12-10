use crate::crdt;
use crate::store;
use alloy_evm::revm::{
    DatabaseRef,
    state::{Account, AccountStatus, EvmState, EvmStorageSlot},
};
use alloy_primitives::{Address, U256};
use rayon::prelude::*;

use super::store::OverlayWrite;
use crate::crdt::{Crdt, Scalar, Type};

/// Clones `account`'s info, original info, transaction id and status, leaving its storage out.
pub(super) fn clone_without_storage(account: &Account) -> Account {
    let mut kept = Account::from(account.info.clone());
    *kept.original_info_mut() = account.original_info();
    kept.transaction_id = account.transaction_id;
    kept.status = account.status;
    kept
}

#[derive(Clone, Debug)]
pub struct StateOverlay<Store = EvmState> {
    state: Store,
    balance_nonce_handler: fn(&mut Account, &Account) -> Result<(), crdt::Error>,
}

impl<Store> StateOverlay<Store> {
    /// Wraps `state` with the balance and nonce strategy used when applying changes.
    pub fn new(
        state: Store,
        balance_nonce_handler: fn(&mut Account, &Account) -> Result<(), crdt::Error>,
    ) -> Self {
        Self {
            state,
            balance_nonce_handler,
        }
    }

    pub(super) fn inner(&self) -> &Store {
        &self.state
    }

    pub(super) fn inner_mut(&mut self) -> &mut Store {
        &mut self.state
    }
}

impl<Store: OverlayWrite> StateOverlay<Store> {
    /// Returns all accounts as one `EvmState`.
    pub(in crate::execution) fn into_inner(self) -> EvmState {
        self.state.into_evm_state()
    }

    /// Applies account changes using the selected balance and nonce strategy.
    pub(in crate::execution) fn apply<DB: DatabaseRef>(
        &mut self,
        incoming: EvmState,
        fallback: Option<&DB>,
    ) -> Result<(), store::Error> {
        self.apply_with_fallbacks(incoming, fallback, fallback)
    }

    /// Applies changes using the supplied fallbacks for accounts and storage slots.
    pub(super) fn apply_with_fallbacks<DB: DatabaseRef>(
        &mut self,
        incoming: EvmState,
        fallback: Option<&DB>,
        slot_fallback: Option<&DB>,
    ) -> Result<(), store::Error> {
        // Step 1 (serial): pair each incoming account with its committed counterpart.
        let accounts = incoming
            .into_iter()
            .map(|(address, incoming)| {
                let mut current = self.take_current(address, fallback, &incoming)?;
                // Take the incoming slots from the overlay, or load them keeping their base values.
                for (&key, slot) in &incoming.storage {
                    if let Some(stored) = self.state.slot(address, key, |stored| stored.cloned()) {
                        current.storage.insert(key, stored);
                    } else {
                        let original = match slot_fallback {
                            Some(db) => db
                                .storage_ref(address, key)
                                .map_err(|error| {
                                    store::Error::Database(format!(
                                        "failed to read account {address} storage slot {key:#x} while applying EVM state. Cause {error:?}"
                                    ))
                                })?,
                            None => slot.original_value(),
                        };
                        current
                            .storage
                            .insert(key, EvmStorageSlot::new(original, slot.transaction_id));
                    }
                }
                Ok::<_, store::Error>((address, current, incoming))
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Step 2 (parallel): merge independent accounts without changing the overlay.
        let merged_accounts: Vec<_> = accounts
            .into_par_iter()
            .map(|(address, current, incoming)| {
                Self::merge_account(address, current, incoming, self.balance_nonce_handler)
            })
            .collect::<Result<_, store::Error>>()?;

        // Step 3: put the merged accounts and their slots back into the overlay.
        self.state
            .write_accounts(merged_accounts.into_iter().collect());
        Ok(())
    }

    /// Merges one account's balance, nonce, status, and storage.
    fn merge_account(
        address: Address,
        mut current: Account,
        incoming: Account,
        balance_nonce_handler: fn(&mut Account, &Account) -> Result<(), crdt::Error>,
    ) -> Result<(Address, Account), store::Error> {
        let current_balance = current.info.balance; // For error msgs only
        let current_nonce = current.info.nonce;
        balance_nonce_handler(&mut current, &incoming).map_err(|error| {
            let original = incoming.original_info();
            store::Error::Transition(format!(
                "failed to apply balance/nonce transition for account {address}. \
                 Baseline balance {current_balance}, nonce {current_nonce}. \
                 Incoming balance {} -> {}, nonce {} -> {}. Cause {error:?}",
                original.balance, incoming.info.balance, original.nonce, incoming.info.nonce,
            ))
        })?;
        // Merge account status across jobs.
        Self::merge_status(&mut current, &incoming);
        if incoming.info.code_hash != incoming.original_info().code_hash {
            current.info.code_hash = incoming.info.code_hash;
            current.info.code = incoming.info.code;
        } else if incoming.info.code_hash == current.info.code_hash && incoming.info.code.is_some()
        {
            current.info.code = incoming.info.code;
        }
        current.transaction_id = incoming.transaction_id;

        // Storage slots take the incoming values; CRDT slots are merged by their mergers.
        for (key, mut value) in incoming.storage {
            if let Some(slot) = current.storage.get(&key) {
                value.original_value = slot.original_value();
            }
            current.storage.insert(key, value);
        }
        Ok((address, current))
    }

    /// Preserves accumulated account status and updates whether the account exists.
    fn merge_status(current: &mut Account, incoming: &Account) {
        // Later reads must retain earlier writes, creation, and deletion markers.
        let persistent_flags =
            AccountStatus::Touched | AccountStatus::Created | AccountStatus::SelfDestructed;
        current.status = (current.status & persistent_flags) | incoming.status;

        // Discard bookkeeping that only applies within one transaction.
        current.status.remove(
            AccountStatus::Cold | AccountStatus::CreatedLocal | AccountStatus::SelfDestructedLocal,
        );

        // A nonempty merged account now exists, even if it was missing when loaded.
        if !current.is_empty() {
            current.status.remove(AccountStatus::LoadedAsNotExisting);
        }
    }

    /// Clones the current account without its storage from the overlay, or loads it from the
    /// fallback.
    fn take_current<DB: DatabaseRef>(
        &self,
        address: Address,
        fallback: Option<&DB>,
        incoming: &Account,
    ) -> Result<Account, store::Error> {
        if let Some(current) = self
            .state
            .account(address, |current| current.map(clone_without_storage))
        {
            return Ok(current);
        }

        match fallback {
            Some(db) => Ok(
                match db.basic_ref(address).map_err(|error| {
                    store::Error::Database(format!(
                        "failed to read account {address} while applying EVM state. Cause {error:?}"
                    ))
                })? {
                    Some(info) => Account::from(info),
                    None => Account::default(),
                },
            ),
            None => Ok(Account::from(incoming.original_info())),
        }
    }
}

impl StateOverlay {
    /// Adds the incoming balance and nonce changes to the current account.
    pub fn add_balance_nonce_deltas(
        current: &mut Account,
        incoming: &Account,
    ) -> Result<(), crdt::Error> {
        // Add the balance delta to the initial account's balance.
        current.info.balance = Scalar::with_delta(
            current.info.balance,
            U256::delta_between(incoming.original_info().balance, incoming.info.balance),
        )?
        .apply_delta()?
        .value;

        // Add the nonce delta to the initial account's nonce.
        current.info.nonce = Scalar::with_delta(
            current.info.nonce,
            u64::delta_between(incoming.original_info().nonce, incoming.info.nonce),
        )?
        .apply_delta()?
        .value;
        Ok(())
    }

    /// Copies the incoming balance and nonce from a subsequent state.
    pub fn copy_balance_nonce(
        current: &mut Account,
        incoming: &Account,
    ) -> Result<(), crdt::Error> {
        current.info.balance = incoming.info.balance;
        current.info.nonce = incoming.info.nonce;
        Ok(())
    }
}
