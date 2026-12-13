use super::*;
use crate::execution::workload::{ID, Job, JobSequence, ParaBlockConfig, job_runner};
use crate::execution::{
    ApiAddress, ArcologyBlockExecutorFactory, ArcologyEvmFactory, ArcologyTx, CallRouter,
    I256Handler, IU256, RuntimeHandler, SetHandler, U256Handler, key::Key, scalar,
};
use crate::namespace::Namespace;
use alloy_evm::revm::{
    context::TxEnv,
    context_interface::result::{ExecutionResult, ResultAndState},
    database::InMemoryDB,
};
use alloy_evm::{Evm, EvmEnv, EvmFactory, FromRecoveredTx, RecoveredTx};
use alloy_op_evm::{OpBlockExecutionCtx, block::OpAlloyReceiptBuilder};
use alloy_op_hardforks::OpChainHardforks;
use alloy_primitives::{Signature, TxKind, hex, keccak256};
use op_alloy::consensus::{OpTxEnvelope, OpTypedTransaction};
use op_revm::OpHaltReason;
use std::{path::PathBuf, process::Command};

const ORIGIN: Address = Address::repeat_byte(0x11);
/// Returns the word 42.
const ANSWER: Address = Address::repeat_byte(0x21);
/// Reverts with the word 7.
const FAILING: Address = Address::repeat_byte(0x22);
/// With calldata it stores 42 in slot 0; without, it returns slot 0.
const STORE: Address = Address::repeat_byte(0x23);
/// Emits one empty log.
const LOGGER: Address = Address::repeat_byte(0x24);
/// Deploys a contract whose code is the word 42.
const FACTORY: Address = Address::repeat_byte(0x25);
/// Adds 1 to slot 0.
const INCREMENT: Address = Address::repeat_byte(0x26);
/// Deploys ANSWER's code with CREATE2, salted with the calldata word.
const FACTORY2: Address = Address::repeat_byte(0x27);
/// Holds 5 wei; with calldata it self-destructs to address 0, without it stops.
const DESTRUCT: Address = Address::repeat_byte(0x28);
/// Holds 10 wei and sends 1 wei to the address in the calldata word.
const PAYER: Address = Address::repeat_byte(0x29);
/// Stores EMPTY's code hash in slot 0.
const HASHER: Address = Address::repeat_byte(0x2a);
/// Never exists in the store.
const EMPTY: Address = Address::repeat_byte(0x2b);
/// Stores FACTORY2's code size in slot 0.
const SIZER: Address = Address::repeat_byte(0x2c);
/// Stores FACTORY2's code hash in slot 0.
const FACTORY2_HASHER: Address = Address::repeat_byte(0x2d);
/// ANSWER's code, deployed by FACTORY and FACTORY2.
const ANSWER_CODE: [u8; 10] = [0x60, 0x2a, 0x60, 0, 0x52, 0x60, 0x20, 0x60, 0, 0xf3];
/// Gas of a transaction that runs its jobs to the end.
const GAS: u64 = 1_000_000;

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

/// The key of ORIGIN's U256 `handle`, bounded by 100, and its slots.
fn counter(handle: u8) -> (B256, scalar::Scalar) {
    let key = scalar::KeyCodec::encode(
        Namespace::U256,
        scalar::Flag::User,
        scalar::Property::Value as u8,
        Address::with_last_byte(handle),
    );
    (
        key.into(),
        scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::U256, key)),
    )
}

/// A store holding the contracts and ORIGIN's U256s 7 and 8; 8 holds a pending +100.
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
        (LOGGER, vec![0x60, 0, 0x60, 0, 0xa0, 0x00]),
        (
            INCREMENT,
            vec![0x60, 0, 0x54, 0x60, 0x01, 0x01, 0x60, 0, 0x55, 0x00],
        ),
        (
            FACTORY,
            // Stores ANSWER's code as init code, then creates from its 10 bytes.
            vec![
                0x69, 0x60, 0x2a, 0x60, 0, 0x52, 0x60, 0x20, 0x60, 0, 0xf3, 0x60, 0, 0x52, 0x60,
                0x0a, 0x60, 0x16, 0x60, 0, 0xf0, 0x00,
            ],
        ),
        (
            FACTORY2,
            // As FACTORY, with CREATE2 salted by CALLDATALOAD(0).
            [
                &[0x69][..],
                &ANSWER_CODE,
                &[
                    0x60, 0, 0x52, 0x60, 0, 0x35, 0x60, 0x0a, 0x60, 0x16, 0x60, 0, 0xf5, 0x00,
                ],
            ]
            .concat(),
        ),
        (
            DESTRUCT,
            vec![0x36, 0x15, 0x60, 0x08, 0x57, 0x60, 0, 0xff, 0x5b, 0x00],
        ),
        (
            PAYER,
            // CALL(gas, CALLDATALOAD(0), 1 wei, no input, no output).
            vec![
                0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0x01, 0x60, 0, 0x35, 0x5a, 0xf1, 0x00,
            ],
        ),
        (
            HASHER,
            [&[0x73][..], EMPTY.as_slice(), &[0x3f, 0x60, 0, 0x55, 0x00]].concat(),
        ),
        (
            SIZER,
            [
                &[0x73][..],
                FACTORY2.as_slice(),
                &[0x3b, 0x60, 0, 0x55, 0x00],
            ]
            .concat(),
        ),
        (
            FACTORY2_HASHER,
            [
                &[0x73][..],
                FACTORY2.as_slice(),
                &[0x3f, 0x60, 0, 0x55, 0x00],
            ]
            .concat(),
        ),
    ];
    for (address, code) in codes {
        let code = Bytecode::new_raw(code.into());
        let balance = match address {
            DESTRUCT => U256::from(5),
            PAYER => U256::from(10),
            _ => U256::ZERO,
        };
        db.insert_account_info(
            address,
            AccountInfo {
                balance,
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
    }
    // A balance makes ORIGIN exist, else its slots read as zero.
    db.insert_account_info(
        ORIGIN,
        AccountInfo {
            balance: U256::from(1),
            ..Default::default()
        },
    );
    for handle in [7, 8] {
        db.insert_account_storage(ORIGIN, counter(handle).1.max, U256::from(100))
            .unwrap();
    }
    // As after the caller's own `add(100)`, before its jobs run.
    db.insert_account_storage(ORIGIN, counter(8).1.pos_delta, U256::from(100))
        .unwrap();
    db
}

/// Sends `jobs` to the Multiprocessor from ORIGIN with `gas_limit`; unless `orphan`, the EVM gets
/// the store as its parent and a runner over its own pool, as the sequence executor gives it.
/// Returns the result with the caller's state and the accesses the hooks recorded for the caller.
fn run_jobs(
    jobs: Vec<IMultiprocessor::Job>,
    orphan: bool,
    gas_limit: u64,
) -> (ResultAndState<OpHaltReason>, RecorderOutput) {
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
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
    let executed = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: ORIGIN,
            kind: TxKind::Call(ApiAddress::Multiprocessor.address()),
            data: IMultiprocessor::runCall { jobs }.abi_encode().into(),
            gas_limit,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    (executed, evm.precompiles_mut().api_reads.drain())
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
    let (executed, _) = run_jobs(vec![job(ANSWER, &[]), job(FAILING, &[])], false, GAS);

    assert_eq!(
        results(&executed.result),
        vec![(true, word(42)), (false, word(7))]
    );
}

/// Two jobs reading and writing the same slot conflict: the block's checkers reject one of them,
/// and only the other's write reaches the caller.
#[test]
fn conflicting_jobs_leave_one_rejected() {
    let (executed, _) = run_jobs(vec![job(INCREMENT, &[]), job(INCREMENT, &[])], false, GAS);

    assert_eq!(
        executed.state[&INCREMENT].storage[&U256::ZERO].present_value(),
        U256::from(1)
    );

    let succeeded = results(&executed.result)
        .iter()
        .filter(|(success, _)| *success)
        .count();
    assert_eq!(succeeded, 1);
}

/// Only the accepted jobs' accesses reach the caller's recorder: the reader, rejected against the
/// writers, keeps only its gas.
#[test]
fn only_accepted_jobs_accesses_reach_the_caller() {
    let (executed, accesses) = run_jobs(
        vec![job(STORE, &[1]), job(STORE, &[1]), job(STORE, &[])],
        false,
        GAS,
    );

    assert!(executed.result.is_success());
    assert_eq!(succeeded(&executed), 2);
    let slot = accesses
        .iter()
        .find(|record| record.key == Key::Storage(STORE, U256::ZERO))
        .expect("the jobs' slot access is recorded");
    assert_eq!(slot.data.operations.writes.count(), 2);
    assert_eq!(slot.data.operations.reads.count(), 0);
}

/// A slot a job only reads stays loaded in the caller's state, as a call would leave it.
#[test]
fn a_slot_a_job_reads_stays_in_the_callers_state() {
    let (executed, _) = run_jobs(vec![job(STORE, &[])], false, GAS);

    assert_eq!(succeeded(&executed), 1);
    let slot = &executed.state[&STORE].storage[&U256::ZERO];
    assert!(!slot.is_changed());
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

    let (executed, _) = run_jobs(vec![outer], false, GAS);

    let outcomes = results(&executed.result);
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
    let one = run_jobs(vec![job(ANSWER, &[])], false, GAS)
        .0
        .result
        .tx_gas_used();
    let two = run_jobs(vec![job(ANSWER, &[]), job(FAILING, &[])], false, GAS)
        .0
        .result
        .tx_gas_used();

    // At least the second job's intrinsic gas.
    assert!(two >= one + 21_000);
}

/// A run that executes pays the Multiprocessor base fee on top of its jobs' gas; one that reverts
/// before running doesn't.
#[test]
fn a_run_pays_the_multiprocessor_base_fee() {
    let ran = run_jobs(vec![job(ANSWER, &[])], false, GAS)
        .0
        .result
        .tx_gas_used();
    let reverted = run_jobs(vec![job(ANSWER, &[])], true, GAS)
        .0
        .result
        .tx_gas_used();

    // The base fee on top of the job's gas.
    assert!(ran > reverted + Surcharge::multiprocessor_base_fee());
}

/// Without a parent and runner the call reverts.
#[test]
fn run_reverts_without_a_runner() {
    let (executed, _) = run_jobs(vec![job(ANSWER, &[])], true, GAS);

    assert!(matches!(executed.result, ExecutionResult::Revert { .. }));
}

/// A job's slot write lands in the caller's state; the origin's nonce counts only its own
/// transaction, not the jobs' deposits.
#[test]
fn a_jobs_writes_land_in_the_caller_without_bumping_the_origin_nonce() {
    let (executed, _) = run_jobs(vec![job(STORE, &[1]), job(ANSWER, &[])], false, GAS);

    assert!(
        results(&executed.result)
            .iter()
            .all(|(success, _)| *success)
    );
    assert_eq!(
        executed.state[&STORE].storage[&U256::ZERO].present_value(),
        U256::from(42)
    );
    assert_eq!(executed.state[&ORIGIN].info.nonce, 1);
}

/// Concurrent jobs' deltas to one U256 both land: the caller holds their sum as its pending delta.
#[test]
fn concurrent_jobs_deltas_merge_into_the_caller() {
    let (key, slots) = counter(7);
    let add = |delta: u64| IMultiprocessor::Job {
        target: ApiAddress::U256.address(),
        data: IU256::addCall {
            key,
            delta: U256::from(delta),
        }
        .abi_encode()
        .into(),
    };

    let (executed, _) = run_jobs(vec![add(2), add(3)], false, GAS);

    assert!(
        results(&executed.result)
            .iter()
            .all(|(success, _)| *success)
    );
    assert_eq!(
        executed.state[&ORIGIN].storage[&slots.pos_delta].present_value(),
        U256::from(5)
    );
}

/// Jobs subtracting from a U256 that already holds a pending +100 both land: each job's record
/// counts only its own -40, so the checkers see 100 - 80 = 20, within [0, 100].
#[test]
fn jobs_over_a_pending_delta_count_only_their_own() {
    let (key, slots) = counter(8);
    let sub = IMultiprocessor::Job {
        target: ApiAddress::U256.address(),
        data: IU256::subCall {
            key,
            delta: U256::from(40),
        }
        .abi_encode()
        .into(),
    };

    let (executed, _) = run_jobs(vec![sub.clone(), sub], false, GAS);

    assert!(
        results(&executed.result)
            .iter()
            .all(|(success, _)| *success)
    );
    // The pending delta nets to +100 - 80.
    let present = |key| {
        executed.state[&ORIGIN]
            .storage
            .get(&key)
            .map_or(U256::ZERO, |slot| slot.present_value())
    };
    let scalar = crate::execution::scalar::Scalar::decode::<U256>(
        [
            slots.min,
            slots.max,
            slots.value,
            slots.pos_delta,
            slots.neg_delta,
        ]
        .map(present),
    )
    .unwrap();
    assert_eq!(
        scalar.delta,
        Some(crate::crdt::state::DeltaOp::Add(U256::from(20)))
    );
}

/// An accepted job's logs reach the caller's transaction.
#[test]
fn a_jobs_logs_reach_the_caller() {
    let (executed, _) = run_jobs(vec![job(LOGGER, &[])], false, GAS);

    let logs = executed.result.logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].address, LOGGER);
}

/// A contract a job deploys is created in the caller's state, and its deployer's nonce bump stays.
#[test]
fn a_contract_a_job_deploys_is_created_in_the_caller() {
    let (executed, _) = run_jobs(vec![job(FACTORY, &[])], false, GAS);

    assert!(
        results(&executed.result)
            .iter()
            .all(|(success, _)| *success)
    );
    let created = &executed.state[&FACTORY.create(0)];
    assert!(created.is_created());
    assert_eq!(
        created.info.code.as_ref().unwrap().original_bytes(),
        word(42)
    );
    assert_eq!(executed.state[&FACTORY].info.nonce, 1);
}

/// The number of jobs that succeeded; a rejected job reads as reverted.
fn succeeded(executed: &ResultAndState<OpHaltReason>) -> usize {
    results(&executed.result)
        .iter()
        .filter(|(success, _)| *success)
        .count()
}

/// A job running `target` with the address `to` as its calldata word.
fn job_to(target: Address, to: Address) -> IMultiprocessor::Job {
    IMultiprocessor::Job {
        target,
        data: Bytes::copy_from_slice(to.into_word().as_slice()),
    }
}

/// A job deploying ANSWER's code from FACTORY2 with `salt`.
fn salted(salt: u64) -> IMultiprocessor::Job {
    IMultiprocessor::Job {
        target: FACTORY2,
        data: word(salt),
    }
}

/// CREATE2 from one contract with different salts deploys to different addresses: the jobs share
/// only the deployer's nonce, whose bumps add up, and running its code doesn't meet them.
#[test]
fn create2_jobs_with_different_salts_from_one_contract_all_land() {
    let (executed, _) = run_jobs(vec![salted(1), salted(2)], false, GAS);

    assert_eq!(succeeded(&executed), 2);
    assert_eq!(executed.state[&FACTORY2].info.nonce, 2);
    for salt in [1u64, 2] {
        let address =
            FACTORY2.create2(U256::from(salt).to_be_bytes::<32>(), keccak256(ANSWER_CODE));
        assert!(executed.state[&address].is_created());
    }
}

/// Jobs deploying to one address conflict on its code, which each loads and writes: CREATE2 with
/// the same salt, and CREATE from the same nonce. One of them lands.
#[test]
fn jobs_deploying_to_one_address_conflict() {
    for jobs in [
        vec![salted(1), salted(1)],
        vec![job(FACTORY, &[]), job(FACTORY, &[])],
    ] {
        let (executed, _) = run_jobs(jobs, false, GAS);

        assert_eq!(succeeded(&executed), 1);
    }
}

/// A call to an address without code loads it, a read of its code, so it conflicts with a job
/// deploying there.
#[test]
fn a_call_to_an_address_another_job_deploys_to_conflicts() {
    let (executed, _) = run_jobs(
        vec![job(FACTORY, &[]), job(FACTORY.create(0), &[])],
        false,
        GAS,
    );

    assert_eq!(succeeded(&executed), 1);
}

/// A self-destruct sends the contract's whole balance, a read of it, so it conflicts with a job
/// paying the contract.
#[test]
fn a_self_destruct_conflicts_with_a_payment_to_the_contract() {
    let (executed, _) = run_jobs(
        vec![job(DESTRUCT, &[1]), job_to(PAYER, DESTRUCT)],
        false,
        GAS,
    );

    assert_eq!(succeeded(&executed), 1);
}

/// EXTCODEHASH reads whether the account exists, so it conflicts with a job funding that empty
/// account.
#[test]
fn a_code_hash_read_conflicts_with_funding_the_account() {
    let (executed, _) = run_jobs(vec![job(HASHER, &[]), job_to(PAYER, EMPTY)], false, GAS);

    assert_eq!(succeeded(&executed), 1);
}

/// Reading a contract's code doesn't meet a job bumping its nonce: they are different fields.
#[test]
fn reading_a_contracts_code_does_not_conflict_with_its_nonce_bump() {
    let (executed, _) = run_jobs(vec![job(SIZER, &[]), salted(1)], false, GAS);

    assert_eq!(succeeded(&executed), 2);
}

/// A code-hash read of a contract doesn't meet a job bumping its nonce: the nonce has its own
/// scalar key, apart from the account.
#[test]
fn a_code_hash_read_does_not_conflict_with_a_nonce_bump() {
    let (executed, _) = run_jobs(vec![job(FACTORY2_HASHER, &[]), salted(1)], false, GAS);

    assert_eq!(succeeded(&executed), 2);
}

/// A run that runs out of gas after its jobs reverts with its frame: none of their changes stay.
#[test]
fn a_failed_run_leaves_no_job_changes() {
    // Enough for either job alone, not for both.
    let (executed, _) = run_jobs(vec![job(STORE, &[1]), job(ANSWER, &[])], false, 75_000);

    assert!(!executed.result.is_success());
    assert!(
        executed
            .state
            .get(&STORE)
            .and_then(|account| account.storage.get(&U256::ZERO))
            .is_none_or(|slot| slot.present_value().is_zero())
    );
}

/// A transaction with its signer, as the sequence executor takes it.
struct Recovered {
    tx: OpTxEnvelope,
    signer: Address,
}

/// Hands the executor the transaction and its signer.
impl RecoveredTx<OpTxEnvelope> for Recovered {
    /// Returns the transaction.
    fn tx(&self) -> &OpTxEnvelope {
        &self.tx
    }

    /// Returns the signer.
    fn signer(&self) -> &Address {
        &self.signer
    }
}

/// A gas-free legacy transaction from ORIGIN at `nonce` to `to` with `input`.
fn legacy(nonce: u64, to: TxKind, input: Bytes) -> (ArcologyTx, Recovered) {
    let mut typed = OpTypedTransaction::Legacy(Default::default());
    let OpTypedTransaction::Legacy(tx) = &mut typed else {
        unreachable!()
    };
    tx.nonce = nonce;
    tx.to = to;
    tx.input = input;
    tx.gas_limit = 30_000_000;
    let tx = OpTxEnvelope::new_unhashed(typed, Signature::new(U256::from(1), U256::from(1), false));
    (
        ArcologyTx::from_recovered_tx(&tx, ORIGIN),
        Recovered { tx, signer: ORIGIN },
    )
}

/// Runs the Go repo's multiprocessor tests, ported to the Rust APIs in `tests/multiprocessor/` and
/// compiled with solc against the concurrent checkout's contracts. ORIGIN deploys every contract
/// with `test*` functions, then sends those functions in name order, in one sequence, so each EVM
/// gets its parent reader and job runner as in a block. Set `ARCOLOGY_CONCURRENT_ROOT` and `SOLC`
/// to override the checkout and compiler paths.
#[test]
#[ignore = "requires the concurrent checkout and Solidity compiler"]
fn ported_solidity_tests() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = std::env::var_os("ARCOLOGY_CONCURRENT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("..").join("..").join("go").join("concurrent"));
    let solc = std::env::var_os("SOLC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if cfg!(windows) {
                root.join("test")
                    .join("solc")
                    .join("windows-amd64")
                    .join("0.8.38")
                    .join("solc.exe")
            } else {
                PathBuf::from("solc")
            }
        });
    let sources = manifest
        .join("src")
        .join("execution")
        .join("hooks")
        .join("tests")
        .join("multiprocessor");
    let mut files: Vec<_> = std::fs::read_dir(&sources)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().ends_with(".t.sol"))
        .collect();
    files.sort();
    let output = Command::new(&solc)
        .current_dir(&sources)
        .args(["--base-path", ".", "--include-path"])
        .arg(&root)
        .args(["--bin", "--hashes"])
        .args(&files)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {}: {error}", solc.display()));
    assert!(
        output.status.success(),
        "solc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let compiled = String::from_utf8(output.stdout).expect("solc output is not UTF-8");

    let mut router = CallRouter::new();
    router
        .register(ApiAddress::Set.address(), SetHandler)
        .unwrap();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    router
        .register(ApiAddress::I256.address(), I256Handler)
        .unwrap();
    router
        .register(ApiAddress::Runtime.address(), RuntimeHandler)
        .unwrap();
    let factory = ArcologyBlockExecutorFactory::new(
        OpAlloyReceiptBuilder::default(),
        OpChainHardforks::op_mainnet(),
        ArcologyEvmFactory::try_new(router).unwrap(),
    );
    let mut env: EvmEnv<op_revm::OpSpecId> = EvmEnv::default();
    env.block_env.gas_limit = 1_000_000_000;
    let runner = job_runner(
        factory.clone(),
        ParaBlockConfig {
            env: env.clone(),
            ctx: OpBlockExecutionCtx::default(),
        },
        Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
        ),
        0,
        None,
    );

    let mut failures = Vec::new();
    for section in compiled.split("======= ").skip(1) {
        let (header, body) = section.split_once(" =======").unwrap();
        let contract = header.rsplit(':').next().unwrap();
        let mut tests: Vec<(&str, &str)> = body
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter(|(_, signature)| signature.starts_with("test"))
            .collect();
        if tests.is_empty() {
            continue;
        }
        tests.sort_by_key(|(_, signature)| *signature);
        let code = body
            .lines()
            .skip_while(|line| *line != "Binary:")
            .nth(1)
            .unwrap_or_else(|| panic!("solc output missing bytecode for {contract}"));

        // The deployment, then each test function at the next nonce.
        let address = ORIGIN.create(0);
        let calls = std::iter::once((TxKind::Create, hex::decode(code).unwrap())).chain(
            tests
                .iter()
                .map(|(selector, _)| (TxKind::Call(address), hex::decode(selector).unwrap())),
        );
        let jobs = calls
            .enumerate()
            .map(|(index, (to, input))| {
                let index = index as u64;
                Job::new(
                    ID {
                        job: index,
                        ..ID::new(0, index)
                    },
                    legacy(index, to, input.into()),
                )
            })
            .collect();
        let (mut outcomes, _) = JobSequence::new(jobs)
            .run(
                &factory,
                &Arc::new(crate::execution::StateDb::default()),
                env.clone(),
                OpBlockExecutionCtx::default(),
                &runner,
            )
            .unwrap();

        let names = std::iter::once("deployment").chain(tests.iter().map(|(_, name)| *name));
        for (outcome, name) in outcomes.iter_mut().zip(names) {
            match outcome.result_and_state() {
                Ok(executed) if executed.result.is_success() => println!("PASS {contract}.{name}"),
                Ok(executed) => failures.push(format!("{contract}.{name}: {:?}", executed.result)),
                Err(error) => failures.push(format!("{contract}.{name}: {error}")),
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
