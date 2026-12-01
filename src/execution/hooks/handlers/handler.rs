//! `CallHandler`, the handler behind one reserved address.

use alloy_evm::EvmInternals;
use alloy_primitives::U256;

use super::super::{CallInput, CallOutput};
use crate::execution::{CallHookError, Recorder};

/// Handles calls for one reserved address.
pub trait CallHandler: Send + Sync {
    /// Executes the API call, returning output or a handler failure.
    fn call(
        &self,
        key: U256,
        input: &CallInput<'_>,
        internals: &mut EvmInternals<'_>,
        api_reads: &mut Recorder,
    ) -> Result<CallOutput, CallHookError>;

    /// Recognizes storage slots owned by this API, for any handle.
    fn is_valid_slot(&self, slot: U256) -> bool;
}

impl<F> CallHandler for F
where
    F: Fn(&CallInput<'_>) -> Result<CallOutput, CallHookError> + Send + Sync,
{
    fn call(
        &self,
        _key: U256,
        input: &CallInput<'_>,
        _internals: &mut EvmInternals<'_>,
        _api_reads: &mut Recorder,
    ) -> Result<CallOutput, CallHookError> {
        self(input)
    }

    fn is_valid_slot(&self, _slot: U256) -> bool {
        false
    }
}
