use alloy_evm::EvmInternals;
use alloy_primitives::{Address, U256};
use std::cell::RefCell;

use crate::execution::CallHookError;
use crate::store::SlotStore;

/// Reads and writes slots through the current EVM journal.
impl SlotStore for EvmInternals<'_> {
    type Error = CallHookError;

    fn read(&mut self, owner: Address, slot: U256) -> Result<U256, Self::Error> {
        self.sload(owner, slot)
            .map(|value| value.data)
            .map_err(|error| CallHookError::Handler(error.to_string()))
    }

    fn write(&mut self, owner: Address, slot: U256, value: U256) -> Result<(), Self::Error> {
        self.touch_account(owner)
            .map_err(|error| CallHookError::Handler(error.to_string()))?;
        self.sstore(owner, slot, value)
            .map(|_| ())
            .map_err(|error| CallHookError::Handler(error.to_string()))
    }
}

/// Slots as they stood when the transaction started, read through the journal.
#[derive(Clone, Copy)]
pub struct Original<T>(pub T);

/// Reads the slots' values at transaction start; nothing writes them.
impl SlotStore for Original<&RefCell<&mut EvmInternals<'_>>> {
    type Error = CallHookError;

    fn read(&mut self, owner: Address, slot: U256) -> Result<U256, Self::Error> {
        let mut internals = self.0.borrow_mut();
        let mut account = internals
            .load_account_mut(owner)
            .map_err(|error| CallHookError::Handler(error.to_string()))?;
        let loaded = account
            .data
            .sload(slot, false)
            .map_err(|error| CallHookError::Handler(format!("{error:?}")))?;
        Ok(loaded.data.original_value)
    }

    fn write(&mut self, _owner: Address, _slot: U256, _value: U256) -> Result<(), Self::Error> {
        Err(CallHookError::Handler(
            "original values are read-only".into(),
        ))
    }
}
