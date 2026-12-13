use alloy_evm::{
    Database, EvmInternals,
    env::BlockEnvironment,
    revm::{
        context::{Cfg, ContextTr, JournalTr},
        context_interface::cfg::GasParams,
        handler::precompile_output_to_interpreter_result,
        interpreter::{CallInputs, InterpreterResult},
        precompile::{PrecompileError, PrecompileHalt, PrecompileOutput},
        primitives::hardfork::SpecId,
    },
};
use alloy_primitives::{Address, Selector, U256};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt::{self, Debug},
    sync::Arc,
};

use super::super::{CallHookError, Recorder, RegisterHookError};
use super::{CallOutput, ExitStatus, Uuids, handlers::CallHandler};

/// The EVM call operation that reached the hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallScheme {
    Call,
    /// REVM's precompile input intentionally combines these two indirect call
    /// forms because their execution context is identical at that boundary.
    CallCodeOrDelegateCall,
    StaticCall,
}

/// A version-independent view of an EVM call frame.
#[derive(Clone, Copy, Debug)]
pub struct CallInput<'a> {
    pub caller: Address,
    /// Address whose storage/value context is active for the call.
    pub target: Address,
    /// Address containing the invoked code. The router dispatches on this
    /// field, which matters for DELEGATECALL and CALLCODE.
    pub code_address: Address,
    pub value: U256,
    pub input: &'a [u8],
    pub gas_limit: u64,
    pub scheme: CallScheme,
    /// False only while a planned trigger runs its fork phase.
    pub in_join_phase: bool,
    /// The transaction's unique IDs, which `uuid()` takes from.
    pub uuids: &'a Uuids,
    /// The active spec and its gas rules, which price the call's storage.
    pub gas_params: &'a GasParams,
    pub spec: SpecId,
}

/// Routes reserved-address calls to Arcology runtime handlers.
#[derive(Clone, Default)]
pub struct CallRouter {
    // Keep registration and collision checks ordered without building an address list.
    pub(in crate::execution) handlers: BTreeMap<Address, Arc<dyn CallHandler>>,
}

impl fmt::Debug for CallRouter {
    /// Lists registered targets without requiring handlers to implement `Debug`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallRouter")
            .field("addresses", &self.handlers.keys())
            .finish()
    }
}

impl CallRouter {
    /// Creates an empty router.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a handler at an EVM address.
    /// Duplicate addresses return an error and keep the existing handler.
    pub fn register<H>(&mut self, address: Address, handler: H) -> Result<(), RegisterHookError>
    where
        H: CallHandler + 'static,
    {
        match self.handlers.entry(address) {
            Entry::Occupied(_) => Err(RegisterHookError { address }),
            Entry::Vacant(entry) => {
                entry.insert(Arc::new(handler));
                Ok(())
            }
        }
    }

    /// Routes direct, zero-value calls and checks the handler's reported gas usage.
    /// Returns `None` for unregistered targets, or `Some(output)` for handled calls.
    pub fn dispatch(
        &self,
        input: &CallInput<'_>,
        internals: &mut EvmInternals<'_>,
        api_reads: &mut Recorder,
    ) -> Result<Option<CallOutput>, CallHookError> {
        let Some(handler) = self.handlers.get(&input.code_address) else {
            return Ok(None);
        };

        // All Arcology APIs use the direct caller as owner and reject ETH.
        if input.scheme == CallScheme::CallCodeOrDelegateCall
            || input.target != input.code_address
            || !input.value.is_zero()
        {
            return Ok(Some(CallOutput::reverted(0, Vec::new())));
        }

        // Storage APIs carry their key in the first ABI argument.
        let key_offset = Selector::len_bytes();
        let key = input
            .input
            .get(key_offset..key_offset + U256::BYTES)
            .map(U256::from_be_slice)
            .unwrap_or(U256::ZERO);
        let output = handler.call(key, input, internals, api_reads)?;
        if output.gas_used > input.gas_limit {
            return Err(CallHookError::OutOfGas {
                gas_limit: input.gas_limit,
                gas_used: output.gas_used,
            });
        }

        Ok(Some(output))
    }
}

/// Dispatches a REVM call frame through the Arcology hook router.
///
/// Called by [`ArcologyPrecompiles`](super::super::ArcologyPrecompiles) for registered
/// addresses with the frame's full EVM context; hooks get journal-backed `EvmInternals` built
/// from it.
pub fn dispatch_precompile<CTX>(
    router: &CallRouter,
    context: &mut CTX,
    inputs: &CallInputs,
    api_reads: &mut Recorder,
    in_join_phase: bool,
    uuids: &Uuids,
) -> Result<InterpreterResult, String>
where
    CTX: ContextTr<Block: BlockEnvironment, Journal: JournalTr<Database: Database> + Debug>,
{
    let scheme = if inputs.is_static {
        CallScheme::StaticCall
    } else if inputs.target_address == inputs.bytecode_address {
        CallScheme::Call
    } else {
        CallScheme::CallCodeOrDelegateCall
    };

    // Split the context so the calldata (local buffer) and the journal are borrowed together.
    let (block, tx, cfg, journal, _, local) = context.all_mut();
    let data = inputs.input.as_bytes_local(local);
    let hook_input = CallInput {
        caller: inputs.caller,
        target: inputs.target_address,
        code_address: inputs.bytecode_address,
        value: inputs.call_value(),
        input: &data,
        gas_limit: inputs.gas_limit,
        scheme,
        in_join_phase,
        uuids,
        gas_params: cfg.gas_params(),
        spec: cfg.spec().into(),
    };
    let mut internals = EvmInternals::new(journal, block, cfg, tx);

    let output = match router.dispatch(&hook_input, &mut internals, api_reads) {
        Ok(Some(output)) => {
            let mut result = match output.status {
                ExitStatus::Return => {
                    PrecompileOutput::new(output.gas_used, output.output, inputs.reservoir)
                }
                ExitStatus::Revert => {
                    PrecompileOutput::revert(output.gas_used, output.output, inputs.reservoir)
                }
            };
            result.gas_refunded = output.gas_refunded;
            result
        }
        Ok(None) => {
            return Err(PrecompileError::Fatal(format!(
                "Arcology precompile at {:?} has no registered call hook",
                inputs.bytecode_address
            ))
            .to_string());
        }
        Err(CallHookError::OutOfGas { .. }) => {
            PrecompileOutput::halt(PrecompileHalt::OutOfGas, inputs.reservoir)
        }
        Err(CallHookError::Handler(message)) => {
            return Err(PrecompileError::Fatal(message).to_string());
        }
    };
    Ok(precompile_output_to_interpreter_result(
        output,
        inputs.gas_limit,
    ))
}
