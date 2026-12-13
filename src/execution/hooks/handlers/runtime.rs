use super::super::{CallInput, CallOutput, CallScheme, Gas};
use super::CallHandler;
use crate::execution::key::Key;
use crate::execution::{CallHookError, Recorder};
use crate::orchestrator::meta;
use crate::orchestrator::meta::MetaFieldId;
use crate::orchestrator::planner::Surcharge;
use crate::store::SlotStore;
use alloy_evm::EvmInternals;
use alloy_evm::revm::context_interface::cfg::gas::KECCAK256;
use alloy_primitives::{KECCAK256_EMPTY, U256};
use alloy_sol_types::{SolInterface, SolValue, sol};

sol! {
    interface IRuntime {
        function setJoinable(bytes4 selector, uint64 prepaidGas) external;
        function setSequential(bytes4 selector) external;
        function inJoinPhase(bytes4 selector) external view returns (bool);
        function uuid() external returns (bytes32);
    }
}

/// Marks functions joinable or sequential, reports whether the calling function is in its join
/// phase, and hands out unique IDs.
pub struct RuntimeHandler;

/// Routes the Runtime API calls.
impl CallHandler for RuntimeHandler {
    fn is_valid_slot(&self, slot: U256) -> bool {
        matches!(meta::Codec::decode(slot), Some((property, _, _, _))
            if property == MetaFieldId::TriggerPrepaidGas as u8
                || property == MetaFieldId::Sequential as u8)
    }

    /// Handles `setJoinable` and `setSequential` (constructor only) and `inJoinPhase`, priced as
    /// an SSTORE or SLOAD of the function's setting; a `setSequential` that writes also costs one
    /// sequential base fee. `uuid` returns the transaction's next unique ID.
    fn call(
        &self,
        _key: U256,
        input: &CallInput<'_>,
        internals: &mut EvmInternals<'_>,
        api_recorder: &mut Recorder,
    ) -> Result<CallOutput, CallHookError> {
        let mut gas = Gas::new(input);
        // The setting a constructor-only call writes for one of the caller's functions, and its fee.
        let (field, selector, value, fee) =
            match IRuntime::IRuntimeCalls::abi_decode_validate(input.input) {
                Ok(IRuntime::IRuntimeCalls::setJoinable(call)) => (
                    MetaFieldId::TriggerPrepaidGas,
                    call.selector.0,
                    U256::from(call.prepaidGas),
                    0,
                ),
                Ok(IRuntime::IRuntimeCalls::setSequential(call)) => (
                    MetaFieldId::Sequential,
                    call.selector.0,
                    U256::from(1),
                    Surcharge::sequential_base_fee(),
                ),
                Ok(IRuntime::IRuntimeCalls::inJoinPhase(call)) => {
                    // A joinable function joins unless it runs as a planned trigger's fork phase.
                    let slot =
                        MetaFieldId::TriggerPrepaidGas.slot(input.caller, call.selector.0, 0);
                    gas.read(internals, input.caller, slot)?;
                    let in_join_phase = input.in_join_phase && {
                        api_recorder.log_read(Key::Storage(input.caller, slot));
                        !internals.read(input.caller, slot)?.is_zero()
                    };
                    return Ok(gas.returned(in_join_phase.abi_encode()));
                }
                Ok(IRuntime::IRuntimeCalls::uuid(_)) => {
                    // Priced as the KECCAK256 of the seed and count; it touches no state, so it
                    // conflicts with nothing.
                    gas.charge(KECCAK256 + input.gas_params.keccak256_cost(64));
                    return Ok(gas.returned(input.uuids.next().abi_encode()));
                }
                Err(_) => return Ok(CallOutput::reverted(0, Vec::new())),
            };
        if input.scheme != CallScheme::Call {
            return Ok(CallOutput::reverted(0, Vec::new()));
        }

        // No actual read is performed here, we are just logging the intent to read.
        api_recorder.log_read(Key::Account(input.caller));

        // Make sure the account exists first.
        let caller = internals
            .load_account(input.caller)
            .map_err(|error| CallHookError::Handler(error.to_string()))?;

        // Runtime code is installed only after the constructor finishes.
        if !caller.data.is_created_locally() || caller.data.info.code_hash != KECCAK256_EMPTY {
            return Ok(CallOutput::reverted(0, Vec::new()));
        }
        let slot = field.slot(input.caller, selector, 0);

        // Log that we are writing to the caller's account.
        api_recorder.log_write(Key::Storage(input.caller, slot));
        gas.charge(fee);
        gas.write_slot(internals, input.caller, slot, value)?;
        internals.write(input.caller, slot, value)?;
        Ok(gas.returned(Vec::new()))
    }
}
