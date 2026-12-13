//! Multiprocessor hook: runs a batch of calls in parallel inside the calling transaction.

use super::{ArcologyPrecompiles, Uuids};
use crate::execution::{CrdtSlot, RecorderOutput, StateDb, evm::state::StateOverlay, workload::ID};
use crate::orchestrator::planner::Surcharge;
use crate::store::Foldable;
use alloy_evm::{
    Database, EvmInternals,
    env::BlockEnvironment,
    revm::{
        Context, DatabaseRef, Journal,
        context::{
            Cfg, JournalEntry, JournalEntryTr, JournalTr, Transaction,
            journaled_state::account::JournaledAccountTr,
        },
        database_interface::ErasedError,
        handler::precompile_output_to_interpreter_result,
        interpreter::{CallInputs, InterpreterResult},
        precompile::PrecompileOutput,
        state::{AccountInfo, Bytecode, EvmState},
    },
};
use alloy_primitives::{Address, B256, Bytes, Log, U256};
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

/// Runs jobs from an origin, each with the given gas and the next of the caller's unique IDs, as a
/// block over the caller's view; returns each job's result with its gas used, the merged changes
/// of the conflict-free jobs, their access counts, their logs in job order and the accounts and
/// slots they loaded, or `None` past the depth, job or sub-EVM limit; a rejected job keeps only
/// its gas. Built by the block runner, which holds the block executor factory the provider can't
/// reach.
pub type Runner = Arc<
    dyn Fn(
            Address,
            u64,
            &Uuids,
            Vec<IMultiprocessor::Job>,
            Arc<dyn ParentDb>,
        ) -> Result<
            Option<(
                Vec<(IMultiprocessor::JobResult, u64)>,
                EvmState,
                RecorderOutput,
                Vec<Log>,
                Vec<(Address, Vec<U256>)>,
            )>,
            String,
        > + Send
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
/// the Multiprocessor base fee plus the gas of all jobs. Reverts without a parent or runner, on a static, delegated or
/// value-carrying call, on malformed input, or when the runner declines past its limits. Every
/// conflict-free job's access counts go into the caller's recorder, so the caller's transaction is
/// checked against its siblings with them; the conflict-free jobs' changes, logs and loads go into
/// the caller's journal, as if they were calls. A rejected job leaves only its gas.
pub(super) fn run<BlockEnv, TxEnv, CfgEnv, DB, Chain>(
    precompiles: &mut ArcologyPrecompiles,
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

    // The caller's transaction state over its parent, moved out of the journal while the caller
    // waits and shared by all jobs, its slots read as stored. Each job copies only what it touches.
    let state = Arc::new(std::mem::take(&mut context.journaled_state.inner.state));
    let view = self::parent(StateDb::with_fallback(
        StateOverlay::new(state.clone(), StateOverlay::copy_balance_nonce),
        Some(parent),
    ));
    let origin = context.tx.caller();
    let ran = runner(
        origin,
        inputs.gas_limit,
        &precompiles.uuids,
        call.jobs,
        view,
    );
    // The jobs are done, so the view and every reader of the state are gone.
    context.journaled_state.inner.state =
        Arc::try_unwrap(state).expect("no job holds the caller's state after the run");
    let Some((outcomes, changes, accesses, logs, loads)) = ran? else {
        return revert();
    };
    precompiles.api_reads.merge_output(accesses);
    // Reading merged values, the jobs' CRDT slots hold only their own changes: these join the
    // caller's pending changes, after the rest is written.
    let mut crdt = CrdtSlot::default();
    let native = crdt
        .merge_delta_from(ID::default(), changes)
        .map_err(|error| format!("{error:?}"))?;
    merge(&mut context.journaled_state, origin, native, logs, loads)?;
    let mut internals = EvmInternals::new(
        &mut context.journaled_state,
        &context.block,
        &context.cfg,
        &context.tx,
    );
    for (owner, (sets, scalars)) in crdt.drain() {
        CrdtSlot::apply_owner(&mut internals, owner, sets, scalars)
            .map_err(|error| format!("{error:?}"))?;
    }

    // The base fee and every job's gas are charged, whatever the jobs' verdicts or outcomes.
    let gas = outcomes
        .iter()
        .fold(Surcharge::multiprocessor_base_fee(), |total, (_, gas)| {
            total.saturating_add(*gas)
        });
    let results: Vec<_> = outcomes.into_iter().map(|(result, _)| result).collect();
    let output = IMultiprocessor::runCall::abi_encode_returns(&results);
    finish(PrecompileOutput::new(gas, output.into(), inputs.reservoir))
}

/// Writes the jobs' merged changes, CRDT slots aside, and logs into the caller's journal, so a
/// revert of the caller undoes them. Balances, nonces, code, creations and changed slots take the
/// jobs' values. The origin keeps its nonce: only the jobs' deposits bumped it. Under EIP-6780 a
/// job destroys only an account it created, so a destroyed one keeps only its balance and the
/// touch. The accounts and slots the jobs only loaded are loaded into the journal too, as a call
/// would leave them; one the caller already holds stays as it is.
fn merge<DB: Database>(
    journal: &mut Journal<DB>,
    origin: Address,
    changes: EvmState,
    logs: Vec<Log>,
    loads: Vec<(Address, Vec<U256>)>,
) -> Result<(), String> {
    for (address, changed) in changes {
        let (created, destroyed) = (changed.is_created(), changed.is_selfdestructed());
        let mut account = journal
            .load_account_mut(address)
            .map_err(|error| error.to_string())?
            .data;
        account.set_balance(changed.info.balance);
        if destroyed {
            continue;
        }
        if address != origin && account.nonce() != changed.info.nonce {
            account.set_nonce(changed.info.nonce);
        }
        if *account.code_hash() != changed.info.code_hash {
            let code = changed
                .info
                .code
                .ok_or_else(|| format!("the jobs' code of {address} is missing"))?;
            account.set_code(changed.info.code_hash, code);
        }
        // Created before its slots are written, so they start empty instead of reading the store.
        if created {
            let globally = journal
                .inner
                .state
                .get_mut(&address)
                .expect("the account was loaded above")
                .mark_created_locally();
            journal
                .inner
                .journal
                .push(JournalEntry::account_created(address, globally));
        }
        for (key, slot) in changed.storage {
            if slot.is_changed() {
                journal
                    .sstore(address, key, slot.present_value)
                    .map_err(|error| error.to_string())?;
            }
        }
    }
    for (address, keys) in loads {
        journal
            .load_account(address)
            .map_err(|error| error.to_string())?;
        for key in keys {
            journal
                .sload(address, key)
                .map_err(|error| error.to_string())?;
        }
    }
    for log in logs {
        journal.log(log);
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/multiprocessor.rs"]
mod tests;
