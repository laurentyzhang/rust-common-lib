//! Multiprocessor hook: runs a batch of calls in parallel inside the calling transaction.

use super::ArcologyPrecompiles;
use crate::execution::{StateDb, evm::state::StateOverlay};
use alloy_evm::{
    Database,
    env::BlockEnvironment,
    revm::{
        Context, DatabaseRef, Journal,
        context::{Cfg, Transaction},
        database_interface::ErasedError,
        handler::precompile_output_to_interpreter_result,
        interpreter::{CallInputs, InterpreterResult},
        precompile::PrecompileOutput,
        state::{AccountInfo, Bytecode, EvmState},
    },
};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::{SolCall, sol};
use std::{fmt::Debug, sync::Arc};

/// Maximum multiprocessor nesting depth.
pub(in crate::execution) const MAX_DEPTH: u8 = 4;
/// Maximum jobs per `run` call.
pub(in crate::execution) const MAX_JOBS: usize = 16;
/// Maximum sub-EVMs under one top-level `run`, nested runs included.
pub(in crate::execution) const MAX_VMS: usize = 2048;

sol! {
    /// ABI of `Multiprocessor.sol`; the structs are nested here only to keep their Rust names
    /// apart from the workload `Job`/`JobResult` (the selector is the same).
    interface IMultiprocessor {
        /// One call to run in parallel with the other jobs of the same batch.
        struct Job {
            address target;
            bytes data;
        }

        /// Outcome of one job, in the order the jobs were passed.
        struct JobResult {
            bool success;
            bytes returnData;
        }

        /// Runs the jobs in parallel and returns one result per job.
        function run(Job[] calldata jobs) external returns (JobResult[] memory);
    }
}

/// Runs jobs from an origin, each with the given gas, as a block over the caller's view; returns
/// each job's result with its gas used, and the merged changes of the conflict-free jobs, or
/// `None` past the depth, job or sub-EVM limit. Built by the block runner, which holds the block
/// executor factory the provider can't reach.
pub type Runner = Arc<
    dyn Fn(
            Address,
            u64,
            Vec<IMultiprocessor::Job>,
            Arc<dyn ParentDb>,
        ) -> Result<Option<(Vec<(IMultiprocessor::JobResult, u64)>, EvmState)>, String>
        + Send
        + Sync,
>;

/// The state below an EVM's transaction, as its multiprocessor jobs read it: owned, shareable
/// across threads, and one type at every nesting level.
pub trait ParentDb: DatabaseRef<Error = ErasedError> + Debug + Send + Sync {}

/// Every owned, shareable database with erased errors qualifies.
impl<T: DatabaseRef<Error = ErasedError> + Debug + Send + Sync> ParentDb for T {}

/// Reads `T` with its errors erased, so readers over different databases share one type.
#[derive(Debug)]
struct Erased<T>(T);

/// Forwards every read, erasing the error.
impl<T: DatabaseRef> DatabaseRef for Erased<T> {
    type Error = ErasedError;

    /// Reads the account.
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, ErasedError> {
        self.0.basic_ref(address).map_err(ErasedError::new)
    }

    /// Reads the code.
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, ErasedError> {
        self.0.code_by_hash_ref(code_hash).map_err(ErasedError::new)
    }

    /// Reads the slot.
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, ErasedError> {
        self.0.storage_ref(address, index).map_err(ErasedError::new)
    }

    /// Reads the block hash.
    fn block_hash_ref(&self, number: u64) -> Result<B256, ErasedError> {
        self.0.block_hash_ref(number).map_err(ErasedError::new)
    }
}

/// Makes `state` the parent reader of an EVM's multiprocessor jobs.
pub(in crate::execution) fn parent(
    state: impl DatabaseRef + Debug + Send + Sync + 'static,
) -> Arc<dyn ParentDb> {
    Arc::new(Erased(state))
}

/// Runs a `run(Job[])` call through the provider's runner, every job reading one copy of the
/// caller's transaction state over the provider's parent; returns one result per job and charges
/// the gas of all jobs. Reverts without a parent or runner, on a static, delegated or
/// value-carrying call, on malformed input, or when the runner declines past its limits. The jobs'
/// state changes are not merged yet.
pub(super) fn run<BlockEnv, TxEnv, CfgEnv, DB, Chain>(
    precompiles: &ArcologyPrecompiles,
    context: &mut Context<BlockEnv, TxEnv, CfgEnv, DB, Journal<DB>, Chain>,
    inputs: &CallInputs,
) -> Result<InterpreterResult, String>
where
    BlockEnv: BlockEnvironment,
    TxEnv: Transaction,
    CfgEnv: Cfg,
    DB: Database,
{
    let finish = |output| {
        Ok(precompile_output_to_interpreter_result(
            output,
            inputs.gas_limit,
        ))
    };
    let revert = || finish(PrecompileOutput::revert(0, Bytes::new(), inputs.reservoir));
    let (Some(parent), Some(runner)) = (precompiles.parent.clone(), precompiles.runner.clone())
    else {
        return revert();
    };
    if inputs.is_static
        || inputs.target_address != inputs.bytecode_address
        || !inputs.call_value().is_zero()
    {
        return revert();
    }
    let Ok(call) = IMultiprocessor::runCall::abi_decode(&inputs.input.as_bytes(context)) else {
        return revert();
    };

    // The caller's transaction state over its parent, copied once and shared by all jobs.
    let view = Arc::new(StateDb::with_fallback(
        StateOverlay::new(
            context.journaled_state.inner.state.clone(),
            StateOverlay::copy_balance_nonce,
        ),
        Some(parent),
    ));
    let Some((outcomes, _changes)) =
        runner(context.tx.caller(), inputs.gas_limit, call.jobs, view)?
    else {
        return revert();
    };

    // Every job's gas is charged, whatever its verdict or outcome.
    let gas = outcomes
        .iter()
        .fold(0u64, |total, (_, gas)| total.saturating_add(*gas));
    let results: Vec<_> = outcomes.into_iter().map(|(result, _)| result).collect();
    let output = IMultiprocessor::runCall::abi_encode_returns(&results);
    finish(PrecompileOutput::new(gas, output.into(), inputs.reservoir))
}

#[cfg(test)]
#[path = "tests/multiprocessor.rs"]
mod tests;
