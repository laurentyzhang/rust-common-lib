use super::super::{CallInput, CallOutput, CallScheme, Gas};
use super::CallHandler;
use crate::crdt::codecs::abi::Codec as _;
use crate::crdt::{self, Crdt, state::DeltaOp};
use crate::execution::evm::Original;
use crate::execution::{CallHookError, Recorder, key::Key, scalar};
use crate::namespace::Namespace;
use alloy_evm::EvmInternals;
use alloy_primitives::{I256, U256};
use alloy_sol_types::{SolInterface, SolValue, sol};
use std::cell::RefCell;

sol! {
    interface II256 {
        function init(bytes32 key, int256 min, int256 max) external returns (bytes32);
        function add(bytes32 key, uint256 delta) external returns (bool);
        function sub(bytes32 key, uint256 delta) external returns (bool);
        function get(bytes32 key) external view returns (int256);
    }
}

/// Signed 256-bit scalar operations backed by the caller's storage.
pub struct I256Handler;

impl I256Handler {
    /// Stages `delta` on the scalar, priced as an SSTORE of its Value word, pending delta folded in.
    fn update_delta(
        &self,
        key: U256,
        delta: DeltaOp<U256>,
        input: &CallInput<'_>,
        internals: &mut EvmInternals<'_>,
        recorder: &mut Recorder,
    ) -> Result<CallOutput, CallHookError> {
        if input.scheme == CallScheme::StaticCall {
            return Ok(CallOutput::reverted(0, Vec::new()));
        }
        // The Value word before anything touches it: cold or warm, at transaction start, now.
        let layout = scalar::Scalar::new(key);
        let mut gas = Gas::new(input);
        let cold = Gas::touch(internals, input.caller, layout.value)?;
        let original =
            layout.folded(&mut Original(&RefCell::new(&mut *internals)), input.caller)?;
        let present = layout.folded(internals, input.caller)?;
        let (mut scalar, slots) = layout.load::<I256, _>(internals, input.caller)?;
        if scalar.add_delta(&delta).is_err() {
            return Ok(CallOutput::reverted(0, Vec::new()));
        }
        recorder.log_delta(Key::Storage(input.caller, slots.value));
        slots.store(internals, input.caller, &scalar, recorder)?;
        gas.write(
            cold,
            original,
            present,
            layout.folded(internals, input.caller)?,
        );
        Ok(gas.returned(true.abi_encode()))
    }
}

impl CallHandler for I256Handler {
    fn is_valid_slot(&self, slot: U256) -> bool {
        matches!(
            scalar::KeyCodec::decode(slot),
            Some((scalar::Kind::I256, ..))
        )
    }

    fn call(
        &self,
        key: U256,
        input: &CallInput<'_>,
        internals: &mut EvmInternals<'_>,
        api_reads: &mut Recorder,
    ) -> Result<CallOutput, CallHookError> {
        // Map the caller's key to its internal scalar key.
        let key = scalar::KeyCodec::derive_key(Namespace::I256, key);
        match II256::II256Calls::abi_decode_validate(input.input) {
            Ok(II256::II256Calls::init(call)) => {
                if input.scheme == CallScheme::StaticCall || call.min > call.max {
                    return Ok(CallOutput::reverted(0, Vec::new()));
                }
                let scalar = crdt::Scalar::<I256> {
                    min: call.min,
                    max: call.max,
                    ..Default::default()
                };
                // Priced as SSTOREs of the bounds.
                let layout = scalar::Scalar::new(key);
                let mut gas = Gas::new(input);
                gas.write_slot(internals, input.caller, layout.min, call.min.to_word())?;
                gas.write_slot(internals, input.caller, layout.max, call.max.to_word())?;
                layout.store(internals, input.caller, &scalar, api_reads)?;
                Ok(gas.returned(call.key.abi_encode()))
            }
            Ok(II256::II256Calls::add(call)) => {
                self.update_delta(key, DeltaOp::Add(call.delta), input, internals, api_reads)
            }
            Ok(II256::II256Calls::sub(call)) => {
                self.update_delta(key, DeltaOp::Sub(call.delta), input, internals, api_reads)
            }
            Ok(II256::II256Calls::get(_)) => {
                // Priced as an SLOAD of the Value word.
                let layout = scalar::Scalar::new(key);
                let mut gas = Gas::new(input);
                gas.read(internals, input.caller, layout.value)?;
                let (mut scalar, slots) = layout.load::<I256, _>(internals, input.caller)?;
                api_reads.log_write(Key::Storage(input.caller, slots.value));
                Ok(gas.returned(
                    scalar
                        .apply_delta()
                        .map_err(crate::store::Error::from)?
                        .value
                        .abi_encode(),
                ))
            }
            Err(_) => Ok(CallOutput::reverted(0, Vec::new())),
        }
    }
}
