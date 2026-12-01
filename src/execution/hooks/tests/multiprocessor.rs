use super::*;
use crate::execution::workload::{ParaBlockConfig, job_runner};
use crate::execution::{
    ApiAddress, ArcologyBlockExecutorFactory, ArcologyEvmFactory, ArcologyTx, CallRouter,
};
use alloy_evm::revm::{
    context::TxEnv, context_interface::result::ExecutionResult, database::InMemoryDB,
};
use alloy_evm::{Evm, EvmEnv, EvmFactory};
use alloy_op_evm::{OpBlockExecutionCtx, block::OpAlloyReceiptBuilder};
use alloy_op_hardforks::OpChainHardforks;
use alloy_primitives::TxKind;
use op_revm::OpHaltReason;

const ORIGIN: Address = Address::repeat_byte(0x11);
/// Returns the word 42.
const ANSWER: Address = Address::repeat_byte(0x21);
/// Reverts with the word 7.
const FAILING: Address = Address::repeat_byte(0x22);
/// With calldata it stores 42 in slot 0; without, it returns slot 0.
const STORE: Address = Address::repeat_byte(0x23);

/// One job calling `target` with `data`.
fn job(target: Address, data: &'static [u8]) -> IMultiprocessor::Job {
    IMultiprocessor::Job {
        target,
        data: Bytes::from_static(data),
    }
}

/// The 32-byte word `value`.
fn word(value: u64) -> Bytes {
    Bytes::from(U256::from(value).to_be_bytes::<32>())
}

/// A store holding the three contracts.
fn db() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    let codes = [
        (
            ANSWER,
            vec![0x60, 0x2a, 0x60, 0, 0x52, 0x60, 0x20, 0x60, 0, 0xf3],
        ),
        (
            FAILING,
            vec![0x60, 0x07, 0x60, 0, 0x52, 0x60, 0x20, 0x60, 0, 0xfd],
        ),
        (
            STORE,
            vec![
                0x36, 0x60, 0x0f, 0x57, 0x60, 0, 0x54, 0x60, 0, 0x52, 0x60, 0x20, 0x60, 0, 0xf3,
                0x5b, 0x60, 0x2a, 0x60, 0, 0x55, 0x00,
            ],
        ),
    ];
    for (address, code) in codes {
        let code = Bytecode::new_raw(code.into());
        db.insert_account_info(
            address,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
    }
    db
}

/// Sends `jobs` to the Multiprocessor from ORIGIN; unless `orphan`, the EVM gets the store as its
/// parent and a runner over its own pool, as the sequence executor gives it. Returns the result.
fn run_jobs(jobs: Vec<IMultiprocessor::Job>, orphan: bool) -> ExecutionResult<OpHaltReason> {
    let factory = ArcologyEvmFactory::try_new(CallRouter::new()).unwrap();
    let mut env: EvmEnv<op_revm::OpSpecId> = EvmEnv::default();
    env.block_env.gas_limit = 30_000_000;
    let mut evm = factory.create_evm(db(), env.clone());
    if !orphan {
        let precompiles = evm.precompiles_mut();
        precompiles.parent = Some(parent(db()));
        precompiles.runner = Some(job_runner(
            ArcologyBlockExecutorFactory::new(
                OpAlloyReceiptBuilder::default(),
                OpChainHardforks::op_mainnet(),
                factory,
            ),
            ParaBlockConfig {
                env,
                ctx: OpBlockExecutionCtx::default(),
            },
            Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .build()
                    .unwrap(),
            ),
            0,
            None,
        ));
    }
    evm.transact(ArcologyTx::from(TxEnv {
        caller: ORIGIN,
        kind: TxKind::Call(ApiAddress::Multiprocessor.address()),
        data: IMultiprocessor::runCall { jobs }.abi_encode().into(),
        gas_limit: 1_000_000,
        gas_price: 0,
        ..Default::default()
    }))
    .unwrap()
    .result
}

/// Decodes the `run` results a transaction returned.
fn results(result: &ExecutionResult<OpHaltReason>) -> Vec<(bool, Bytes)> {
    assert!(result.is_success());
    IMultiprocessor::runCall::abi_decode_returns(result.output().unwrap())
        .unwrap()
        .into_iter()
        .map(|result| (result.success, result.returnData))
        .collect()
}

/// Every job runs and returns its own outcome, in call order.
#[test]
fn run_returns_each_jobs_outcome_in_order() {
    let result = run_jobs(vec![job(ANSWER, &[]), job(FAILING, &[])], false);

    assert_eq!(results(&result), vec![(true, word(42)), (false, word(7))]);
}

/// Two jobs writing the same slot conflict: the block's checkers reject one of them.
#[test]
fn conflicting_jobs_leave_one_rejected() {
    let result = run_jobs(vec![job(STORE, &[1]), job(STORE, &[1])], false);

    let succeeded = results(&result)
        .iter()
        .filter(|(success, _)| *success)
        .count();
    assert_eq!(succeeded, 1);
}

/// A job's own `run` reads the same parent through its caller's view and returns its results.
#[test]
fn a_job_can_run_jobs_itself() {
    let inner = IMultiprocessor::runCall {
        jobs: vec![job(ANSWER, &[])],
    }
    .abi_encode();
    let outer = IMultiprocessor::Job {
        target: ApiAddress::Multiprocessor.address(),
        data: inner.into(),
    };

    let result = run_jobs(vec![outer], false);

    let outcomes = results(&result);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].0, "the nested run failed");
    let nested = IMultiprocessor::runCall::abi_decode_returns(&outcomes[0].1).unwrap();
    assert_eq!(nested.len(), 1);
    assert!(nested[0].success);
    assert_eq!(nested[0].returnData, word(42));
}

/// A reverted job's gas is charged like an accepted one's.
#[test]
fn run_charges_the_gas_of_failed_jobs() {
    let one = run_jobs(vec![job(ANSWER, &[])], false).tx_gas_used();
    let two = run_jobs(vec![job(ANSWER, &[]), job(FAILING, &[])], false).tx_gas_used();

    // At least the second job's intrinsic gas.
    assert!(two >= one + 21_000);
}

/// Without a parent and runner the call reverts.
#[test]
fn run_reverts_without_a_runner() {
    let result = run_jobs(vec![job(ANSWER, &[])], true);

    assert!(matches!(result, ExecutionResult::Revert { .. }));
}
