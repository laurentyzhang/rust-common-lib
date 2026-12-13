//! `Gas`, a hook call's gas: priced like the Solidity storage the call stands for.

use alloy_evm::EvmInternals;
use alloy_evm::revm::context_interface::{cfg::GasParams, context::SStoreResult};
use alloy_evm::revm::primitives::hardfork::SpecId;
use alloy_primitives::{Address, Bytes, U256};

use super::{CallInput, CallOutput, ExitStatus};
use crate::execution::CallHookError;

/// A hook call's gas: each word it reads is an SLOAD and each word it writes an SSTORE under the
/// active spec's rules, refunds included; a word is cold until its key is first touched in the
/// transaction.
pub struct Gas {
    params: GasParams,
    istanbul: bool,
    used: u64,
    refunded: i64,
}

/// Charges reads, writes, clears and fees, and returns the call's output with them.
impl Gas {
    /// Starts at zero under the spec `input` runs in.
    pub fn new(input: &CallInput<'_>) -> Self {
        Self {
            params: input.gas_params.clone(),
            istanbul: input.spec.is_enabled_in(SpecId::ISTANBUL),
            used: 0,
            refunded: 0,
        }
    }

    /// Touches `owner`'s slot `key`, returning whether it was cold; it is warm from then on.
    pub fn touch(
        internals: &mut EvmInternals<'_>,
        owner: Address,
        key: U256,
    ) -> Result<bool, CallHookError> {
        internals
            .sload(owner, key)
            .map(|load| load.is_cold)
            .map_err(|error| CallHookError::Handler(error.to_string()))
    }

    /// Charges an SLOAD of the word `owner`'s slot `key` stands for.
    pub fn read(
        &mut self,
        internals: &mut EvmInternals<'_>,
        owner: Address,
        key: U256,
    ) -> Result<(), CallHookError> {
        let cold = Self::touch(internals, owner, key)?;
        self.used += self.params.warm_storage_read_cost()
            + cold as u64 * self.params.cold_storage_additional_cost();
        Ok(())
    }

    /// Charges an SSTORE of a word from `present` to `new`; `original` is its value at transaction
    /// start.
    pub fn write(&mut self, cold: bool, original: U256, present: U256, new: U256) {
        let values = SStoreResult {
            original_value: original,
            present_value: present,
            new_value: new,
        };
        self.used += self.sstore(&values, cold);
        self.refunded += self.params.sstore_refund(self.istanbul, &values);
    }

    /// Charges an SSTORE of `owner`'s slot `key` to `new`, before it is written.
    pub fn write_slot(
        &mut self,
        internals: &mut EvmInternals<'_>,
        owner: Address,
        key: U256,
        new: U256,
    ) -> Result<(), CallHookError> {
        let mut account = internals
            .load_account_mut(owner)
            .map_err(|error| CallHookError::Handler(error.to_string()))?;
        let slot = account
            .data
            .sload(key, false)
            .map_err(|error| CallHookError::Handler(format!("{error:?}")))?;
        let (cold, original, present) = (
            slot.is_cold,
            slot.data.original_value,
            slot.data.present_value,
        );
        self.write(cold, original, present, new);
        Ok(())
    }

    /// Charges clearing `count` cold words set before the transaction, without their refunds.
    pub fn clear(&mut self, count: u64) {
        let values = SStoreResult {
            original_value: U256::ONE,
            present_value: U256::ONE,
            new_value: U256::ZERO,
        };
        self.used += count * self.sstore(&values, true);
    }

    /// Charges `gas` as it is, such as a base fee.
    pub fn charge(&mut self, gas: u64) {
        self.used += gas;
    }

    /// Returns the call's output with its gas.
    pub fn returned(self, output: impl Into<Bytes>) -> CallOutput {
        CallOutput {
            status: ExitStatus::Return,
            gas_used: self.used,
            gas_refunded: self.refunded,
            output: output.into(),
        }
    }

    /// An SSTORE's gas: the static part plus the dynamic part for `values`.
    fn sstore(&self, values: &SStoreResult, cold: bool) -> u64 {
        self.params.sstore_static_gas()
            + self.params.sstore_dynamic_gas(self.istanbul, values, cold)
    }
}
