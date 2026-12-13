use super::generation_tests::{block_state, cache, runner};
use crate::execution::evm::state::StateOverlay;
use crate::execution::set;
use crate::execution::{
    ArcologyBlockExecutorFactory, ArcologyEvmFactory, ArcologyTx, CallRouter, JobResult,
    ParaBlockConfig, Recorder, StateDb,
    workload::{Generation, ID, Job, JobSequence, join},
};
use crate::orchestrator::meta::CalleeId;
use crate::orchestrator::planner::Surcharge;
use crate::orchestrator::resolver::{CommitDecision, CommitVerdict, ConflictDetector};
use alloy_evm::{
    EvmEnv, EvmFactory, FromRecoveredTx, RecoveredTx,
    block::BlockExecutorFactory,
    revm::{
        DatabaseRef,
        state::{Account, AccountInfo, Bytecode, EvmState},
    },
};
use alloy_op_evm::{OpBlockExecutionCtx, block::OpAlloyReceiptBuilder};
use alloy_op_hardforks::OpChainHardforks;
use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
use op_alloy::consensus::{OpTxEnvelope, OpTypedTransaction, TxDeposit};
use op_revm::{OpSpecId, constants::*};
use std::cell::RefCell;
use std::sync::Arc;

const FUNDS: u64 = 10_000_000;

struct Recovered {
    tx: OpTxEnvelope,
    signer: Address,
}

impl RecoveredTx<OpTxEnvelope> for Recovered {
    fn tx(&self) -> &OpTxEnvelope {
        &self.tx
    }
    fn signer(&self) -> &Address {
        &self.signer
    }
}

fn job(
    id: u64,
    caller: Address,
    to: TxKind,
    value: u64,
    input: Bytes,
) -> Job<(ArcologyTx, Recovered)> {
    let mut typed = OpTypedTransaction::Legacy(Default::default());
    let OpTypedTransaction::Legacy(tx) = &mut typed else {
        unreachable!()
    };
    tx.to = to;
    tx.value = U256::from(value);
    tx.input = input;
    tx.gas_limit = 100_000;
    tx.gas_price = 10;
    let tx = OpTxEnvelope::new_unhashed(typed, Signature::new(U256::from(1), U256::from(1), false));
    Job::new(
        ID::new(0, id),
        (
            ArcologyTx::from_recovered_tx(&tx, caller),
            Recovered { tx, signer: caller },
        ),
    )
}

#[test]
fn job_detects_regular_transaction_type() {
    let regular = job(
        0,
        Address::repeat_byte(0x11),
        TxKind::Create,
        0,
        Bytes::new(),
    );
    assert!(!regular.is_l1_deposit);
}

fn factory() -> ArcologyBlockExecutorFactory<OpAlloyReceiptBuilder, OpChainHardforks> {
    ArcologyBlockExecutorFactory::new(
        OpAlloyReceiptBuilder::default(),
        OpChainHardforks::op_mainnet(),
        ArcologyEvmFactory::try_new(CallRouter::new()).unwrap(),
    )
}

fn env(beneficiary: Address) -> EvmEnv<OpSpecId> {
    let mut env: EvmEnv<OpSpecId> = EvmEnv::default();
    env.cfg_env.spec = OpSpecId::REGOLITH;
    env.block_env.timestamp = U256::from(1_700_000_000u64);
    env.block_env.beneficiary = beneficiary;
    env.block_env.basefee = 3;
    env.block_env.gas_limit = 1_000_000;
    env
}

fn account(balance: u64, code: Bytes) -> Account {
    let code = Bytecode::new_raw(code);
    Account::from(AccountInfo {
        balance: U256::from(balance),
        code_hash: code.hash_slow(),
        code: Some(code),
        ..Default::default()
    })
}

fn reject<R: crate::execution::ReceiptStatus, H: Clone>(
    mut outcome: JobResult<R, H>,
    fallback: &(impl DatabaseRef + Sync),
) -> EvmState {
    outcome.verdict = CommitVerdict {
        id: outcome.id,
        decision: CommitDecision::Rejected,
        conflicts: Vec::new(),
    };
    JobSequence::<()>::rebuild_sequence_state(&mut [outcome], fallback).unwrap()
}

#[test]
fn parallel_conflicts_keep_every_fee_and_nonce() {
    let factory = factory();
    let contract = Address::repeat_byte(0x99);
    let beneficiary = Address::repeat_byte(0x88);
    let callers = [
        Address::repeat_byte(0x11),
        Address::repeat_byte(0x22),
        Address::repeat_byte(0x33),
    ];
    let mut state =
        EvmState::from_iter(callers.map(|caller| (caller, account(FUNDS, Bytes::new()))));
    state.insert(
        contract,
        account(
            0,
            Bytes::from_static(&[0x60, 0, 0x54, 0x60, 1, 0x01, 0x60, 0, 0x55, 0]),
        ),
    );
    let fallback = Arc::new(StateDb::new(state));
    let config = ParaBlockConfig {
        env: env(beneficiary),
        ctx: OpBlockExecutionCtx::default(),
    };
    for workers in [1, 3] {
        let pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap(),
        );
        let mut generation = Generation {
            deferred: Default::default(),
            sequences: callers
                .into_iter()
                .enumerate()
                .map(|(id, caller)| JobSequence {
                    jobs: vec![job(
                        id as u64,
                        caller,
                        TxKind::Call(contract),
                        123,
                        Bytes::new(),
                    )],
                    nonce_offsets: Vec::new(),
                })
                .collect(),
        };
        generation.assign_ids(0);
        let (outcomes, committed) = generation
            .run(
                &factory,
                &config,
                &pool,
                &mut ConflictDetector::new(vec![Box::new(set::Expansion::new())]),
                block_state(fallback.clone()),
                &runner(&factory),
            )
            .map(|(raws, state)| (raws, state.into_inner()))
            .unwrap();
        let mut gas = 0;
        let mut accepted = 0;
        for mut raw in outcomes {
            let used = raw
                .result_and_state()
                .as_ref()
                .unwrap()
                .result
                .tx_gas_used();
            gas += used;
            let is_accepted = raw.verdict.decision == CommitDecision::Accepted;
            accepted += u64::from(is_accepted);
            let caller = callers[raw.id.global as usize];
            assert_eq!(committed[&caller].info.nonce, 1);
            assert_eq!(
                committed[&caller].info.balance,
                U256::from(FUNDS - used * 10 - if is_accepted { 123 } else { 0 })
            );
            assert!(raw.receipt.is_some());
        }
        assert_eq!(accepted, 1);
        assert_eq!(committed[&beneficiary].info.balance, U256::from(gas * 7));
        assert_eq!(
            committed[&BASE_FEE_RECIPIENT].info.balance,
            U256::from(gas * 3)
        );
        assert_eq!(committed[&contract].info.balance, U256::from(123));
        assert_eq!(
            committed[&contract].storage[&U256::ZERO].present_value(),
            U256::from(1)
        );
    }
}

#[test]
fn a_surcharged_job_pays_its_final_gas_whether_accepted_or_rejected() {
    let factory = factory();
    let contract = Address::repeat_byte(0x99);
    let beneficiary = Address::repeat_byte(0x88);
    let callers = [Address::repeat_byte(0x11), Address::repeat_byte(0x22)];
    let mut state =
        EvmState::from_iter(callers.map(|caller| (caller, account(FUNDS, Bytes::new()))));
    state.insert(
        contract,
        account(
            0,
            Bytes::from_static(&[0x60, 0, 0x54, 0x60, 1, 0x01, 0x60, 0, 0x55, 0]),
        ),
    );
    let fallback = Arc::new(StateDb::new(state));
    let config = ParaBlockConfig {
        env: env(beneficiary),
        ctx: OpBlockExecutionCtx::default(),
    };
    let pool = Arc::new(rayon::ThreadPoolBuilder::new().build().unwrap());
    // Four conflict peers: 2x the gas used.
    let surcharge = Surcharge::from_conflict_peers(4);
    let mut generation = Generation {
        deferred: Default::default(),
        sequences: callers
            .into_iter()
            .enumerate()
            .map(|(id, caller)| {
                let mut job = job(id as u64, caller, TxKind::Call(contract), 0, Bytes::new());
                job.surcharge = surcharge;
                JobSequence {
                    jobs: vec![job],
                    nonce_offsets: Vec::new(),
                }
            })
            .collect(),
    };
    generation.assign_ids(0);
    let (outcomes, committed) = generation
        .run(
            &factory,
            &config,
            &pool,
            &mut ConflictDetector::new(vec![Box::new(set::Expansion::new())]),
            block_state(fallback.clone()),
            &runner(&factory),
        )
        .map(|(raws, state)| (raws, state.into_inner()))
        .unwrap();
    let mut gas = 0;
    let mut accepted = 0;
    for mut raw in outcomes {
        let used = raw
            .result_and_state()
            .as_ref()
            .unwrap()
            .result
            .tx_gas_used();
        assert_eq!(raw.gas_used(), Some(2 * used));
        gas += 2 * used;
        accepted += u64::from(raw.verdict.decision == CommitDecision::Accepted);
        let caller = callers[raw.id.global as usize];
        assert_eq!(
            committed[&caller].info.balance,
            U256::from(FUNDS - 2 * used * 10)
        );
    }
    assert_eq!(accepted, 1);
    assert_eq!(committed[&beneficiary].info.balance, U256::from(gas * 7));
    assert_eq!(
        committed[&BASE_FEE_RECIPIENT].info.balance,
        U256::from(gas * 3)
    );
}

#[test]
fn rejected_creation_and_evm_revert_keep_their_nonce_and_fee() {
    let caller = Address::repeat_byte(0x11);
    let contract = Address::repeat_byte(0x99);
    let factory = factory();
    let fallback = StateDb::new(EvmState::from_iter([
        (caller, account(FUNDS, Bytes::new())),
        (
            contract,
            account(0, Bytes::from_static(&[0x60, 0, 0x60, 0, 0xfd])),
        ),
    ]));
    for to in [TxKind::Create, TxKind::Call(contract)] {
        let evm = factory.evm_factory().create_evm_with_inspector(
            StateDb::with_fallback(
                StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
                Some(&fallback),
            ),
            env(Address::repeat_byte(0x88)),
            Recorder::new(0),
        );
        let mut executor = factory.create_executor(evm, OpBlockExecutionCtx::default());
        let mut outcome = job(
            0,
            caller,
            to,
            123,
            Bytes::from_static(&[0x60, 1, 0x60, 0, 0x53, 0x60, 1, 0x60, 0, 0xf3]),
        )
        .run(&mut executor);
        outcome.verdict.decision = CommitDecision::Accepted;
        let executed = outcome.result_and_state().as_ref().unwrap();
        assert_eq!(executed.result.is_success(), to == TxKind::Create);
        let fee = outcome.fee;
        assert!(outcome.receipt.is_some());
        let committed = reject(outcome, &fallback);
        assert!(!committed.contains_key(&caller.create(0)));
        assert_eq!(committed[&caller].info.nonce, 1);
        assert_eq!(committed[&caller].info.balance, U256::from(FUNDS) - fee);
    }
}

#[test]
fn rejected_funding_does_not_leak_into_later_fee_balances() {
    let callers = [Address::repeat_byte(0x11), Address::repeat_byte(0x22)];
    let fallback = StateDb::new(EvmState::from_iter(
        callers.map(|caller| (caller, account(FUNDS, Bytes::new()))),
    ));
    let mut local = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
        Some(&fallback),
    );
    let factory = factory();
    let mut raws = Vec::new();
    for (id, caller) in callers.into_iter().enumerate() {
        let evm = factory.evm_factory().create_evm_with_inspector(
            &mut local,
            env(Address::repeat_byte(0x88)),
            Recorder::new(id as u64),
        );
        let mut executor = factory.create_executor(evm, OpBlockExecutionCtx::default());
        let mut outcome = job(
            id as u64,
            caller,
            TxKind::Call(callers[1]),
            1_000_000,
            Bytes::new(),
        )
        .run(&mut executor);
        outcome.verdict.decision = CommitDecision::Accepted;
        assert!(
            outcome
                .result_and_state()
                .as_ref()
                .unwrap()
                .result
                .is_success()
        );
        outcome.id.job = id as u64;
        outcome.verdict.decision = CommitDecision::Rejected;
        raws.push(outcome);
    }
    let committed = JobSequence::<()>::rebuild_sequence_state(&mut raws, &fallback).unwrap();
    for caller in callers {
        assert_eq!(committed[&caller].info.balance, U256::from(FUNDS - 210_000));
        assert_eq!(committed[&caller].info.nonce, 1);
    }
    assert_eq!(
        committed[&Address::repeat_byte(0x88)].info.balance,
        U256::from(42000 * 7)
    );
}

/// The planner guarantees the declared gas total stays below the block gas limit.
#[test]
fn planner_rejects_blocks_exceeding_total_gas_limit() {
    use crate::execution::ArcologyParaBlockExecutor;
    use crate::orchestrator::planner;

    let factory = factory();
    let callers = [Address::repeat_byte(0x11), Address::repeat_byte(0x22)];
    let fallback = Arc::new(StateDb::new(EvmState::from_iter(
        callers.map(|caller| (caller, account(FUNDS, Bytes::new()))),
    )));
    let mut env = env(Address::repeat_byte(0x88));
    env.block_env.gas_limit = 30_000;
    let config = ParaBlockConfig {
        env,
        ctx: OpBlockExecutionCtx::default(),
    };
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap(),
    );

    for count in [1, 2] {
        let transactions = callers[..count].iter().map(|&caller| {
            let mut typed = OpTypedTransaction::Legacy(Default::default());
            let OpTypedTransaction::Legacy(tx) = &mut typed else {
                unreachable!()
            };
            tx.to = TxKind::Call(Address::repeat_byte(0x99));
            tx.gas_limit = 21_000;
            tx.gas_price = 10;
            let tx = OpTxEnvelope::new_unhashed(
                typed,
                Signature::new(U256::from(1), U256::from(1), false),
            );
            (
                ArcologyTx::from_recovered_tx(&tx, caller),
                Recovered { tx, signer: caller },
            )
        });
        let mut planner = planner::Greedy::new(StateDb::default(), Default::default());
        let result = ArcologyParaBlockExecutor::execute_block(
            &factory,
            &config,
            &pool,
            &|_, _| {},
            &cache(fallback.clone()),
            &mut planner,
            transactions,
            &mut |_| {},
        )
        .map(|(outcomes, _)| {
            outcomes
                .iter()
                .filter_map(|raw| raw.gas_used())
                .sum::<u64>()
        });

        // One transaction fits; two declare 42,000 gas, over the 30,000 limit.
        match count {
            1 => assert_eq!(result.unwrap(), 21_000),
            _ => assert!(result.is_err()),
        }
    }
}

/// A single sequence must fit the gas budget across all its transactions.
#[test]
fn single_sequence_respects_total_gas_limit() {
    let caller = Address::repeat_byte(0x11);
    let fallback = Arc::new(StateDb::new(EvmState::from_iter([(
        caller,
        account(FUNDS, Bytes::new()),
    )])));
    let mut env = env(Address::repeat_byte(0x88));
    env.block_env.gas_limit = 30_000;
    let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    checker.set_gas_limit(env.block_env.gas_limit);
    let config = ParaBlockConfig {
        env,
        ctx: OpBlockExecutionCtx::default(),
    };
    let jobs = (0..2)
        .map(|nonce| {
            let mut typed = OpTypedTransaction::Legacy(Default::default());
            let OpTypedTransaction::Legacy(tx) = &mut typed else {
                unreachable!()
            };
            tx.nonce = nonce;
            tx.to = TxKind::Call(Address::repeat_byte(0x99));
            tx.gas_limit = 21_000;
            tx.gas_price = 10;
            let tx = OpTxEnvelope::new_unhashed(
                typed,
                Signature::new(U256::from(1), U256::from(1), false),
            );
            Job::new(
                ID::new(0, nonce),
                (
                    ArcologyTx::from_recovered_tx(&tx, caller),
                    Recovered { tx, signer: caller },
                ),
            )
        })
        .collect();
    let mut generation = Generation::new(vec![JobSequence::new(jobs)]);
    generation.assign_ids(0);
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap(),
    );
    let (outcomes, _) = generation
        .run(
            &factory(),
            &config,
            &pool,
            &mut checker,
            block_state(fallback.clone()),
            &runner(&factory()),
        )
        .map(|(raws, state)| (raws, state.into_inner()))
        .unwrap();

    assert_eq!(
        outcomes
            .iter()
            .filter_map(|raw| raw.gas_used())
            .sum::<u64>(),
        21_000
    );
}

/// Builds a legacy call to `contract` with a joinable selector and `word` as its argument.
fn call(id: u64, caller: Address, contract: Address, word: u8) -> Job<(ArcologyTx, Recovered)> {
    let mut input = vec![0x11, 0x22, 0x33, 0x44];
    input.extend_from_slice(&U256::from(word).to_be_bytes::<32>());
    job(id, caller, TxKind::Call(contract), 0, input.into())
}

#[test]
fn a_rejected_joiner_fails_alone_and_settles_with_its_triggers() {
    use crate::crdt::state::{Status, Tracked};
    use crate::execution::output::ExecutionOutput;
    use crate::orchestrator::resolver::Checker;
    use crate::store::key::Key;

    /// Hands out fixed verdicts.
    struct Verdicts(Vec<CommitVerdict<Key>>);
    /// Ignores the records and returns the fixed verdicts.
    impl Checker<Key> for Verdicts {
        fn import(&mut self, _: Vec<ExecutionOutput<Key, Tracked<Status, Status>>>) {}

        fn check(&mut self) -> Vec<CommitVerdict<Key>> {
            std::mem::take(&mut self.0)
        }
    }

    const PREPAID: u64 = 20_000;
    let factory = factory();
    let contract = Address::repeat_byte(0x99);
    let beneficiary = Address::repeat_byte(0x88);
    let callers = [0x11, 0x22, 0x33, 0x44, 0x55].map(Address::repeat_byte);
    let mut state =
        EvmState::from_iter(callers.map(|caller| (caller, account(FUNDS, Bytes::new()))));
    // Word 2 reads slot 10; any other word w stores 1 in slot w + 10.
    state.insert(
        contract,
        account(
            0,
            Bytes::from_static(&[
                0x60, 0x04, 0x35, 0x80, 0x60, 0x02, 0x14, 0x60, 0x12, 0x57, 0x60, 0x0a, 0x01, 0x60,
                0x01, 0x90, 0x55, 0x00, 0x5b, 0x60, 0x0a, 0x54, 0x00,
            ]),
        ),
    );
    let fallback = Arc::new(StateDb::new(state));
    let config = ParaBlockConfig {
        env: env(beneficiary),
        ctx: OpBlockExecutionCtx::default(),
    };
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap(),
    );
    let sequences = |jobs: Vec<Job<_>>| {
        jobs.into_iter()
            .map(|job| JobSequence {
                jobs: vec![job],
                nonce_offsets: Vec::new(),
            })
            .collect()
    };

    // Two triggers store slot 10.
    let mut triggers = Generation {
        deferred: Default::default(),
        sequences: sequences(
            [0, 1]
                .map(|id| {
                    let mut job = call(id, callers[id as usize], contract, 0);
                    job.meta.trigger_prepaid_gas = PREPAID;
                    job
                })
                .into(),
        ),
    };
    triggers.assign_ids(0);
    let (earlier, state) = triggers
        .run(
            &factory,
            &config,
            &pool,
            &mut ConflictDetector::new(vec![Box::new(set::Expansion::new())]),
            block_state(fallback.clone()),
            &runner(&factory),
        )
        .unwrap();
    assert!(
        earlier
            .iter()
            .all(|raw| raw.verdict.decision == CommitDecision::Accepted)
    );

    // Their joiner stores slot 11, beside a reader of slot 10 and a job storing slot 13; the
    // joiner is rejected.
    let mut joiner = call(2, callers[2], contract, 1);
    joiner.meta.trigger_prepaid_gas = PREPAID;
    joiner.meta.in_join_phase = true;
    let mut joining = Generation {
        deferred: [2].into(),
        sequences: sequences(vec![
            joiner,
            call(3, callers[3], contract, 2),
            call(4, callers[4], contract, 3),
        ]),
    };
    joining.assign_ids(1);
    let ids = joining
        .sequences
        .iter()
        .map(|sequence| sequence.jobs[0].id)
        .collect::<Vec<_>>();
    let mut checker = Verdicts(
        ids.iter()
            .map(|&id| CommitVerdict {
                id,
                decision: if id.global == 2 {
                    CommitDecision::Rejected
                } else {
                    CommitDecision::Accepted
                },
                conflicts: Vec::new(),
            })
            .collect(),
    );
    let (later, state) = joining
        .run(
            &factory,
            &config,
            &pool,
            &mut checker,
            state,
            &runner(&factory),
        )
        .unwrap();
    let committed = state.into_inner();

    // The joiner fails alone: its triggers and the reader of what they wrote stay accepted.
    assert!(earlier.iter().all(|raw| {
        raw.verdict.decision == CommitDecision::Accepted && raw.verdict.conflicts.is_empty()
    }));
    let decisions = later
        .iter()
        .map(|raw| (raw.id.global, raw.verdict.decision))
        .collect::<Vec<_>>();
    assert_eq!(
        decisions,
        vec![
            (2, CommitDecision::Rejected),
            (3, CommitDecision::Accepted),
            (4, CommitDecision::Accepted)
        ]
    );

    // The triggers' slot and the accepted job's slot are stored, the joiner's isn't.
    let slot = |key: u64| {
        committed[&contract]
            .storage
            .get(&U256::from(key))
            .map(|slot| slot.present_value())
            .unwrap_or_default()
    };
    assert_eq!(
        [10, 11, 13].map(slot),
        [U256::from(1), U256::ZERO, U256::from(1)]
    );
    let mut joiner = later.into_iter().next().unwrap();
    let used = joiner
        .result_and_state()
        .as_ref()
        .unwrap()
        .result
        .tx_gas_used();

    // The joiner keeps its nonce, fee, pool and settlement; the triggers get their prepayments'
    // leftover back.
    let triggers = earlier
        .iter()
        .map(|raw| join::Trigger {
            sender: raw.sender,
            gas_price: 10,
            prepaid_gas: PREPAID,
        })
        .collect::<Vec<_>>();
    let pool = join::pool(&triggers, 10);
    let (back, credits) = join::settle(&triggers, callers[2], 10, 100_000, pool, used);
    assert_eq!(committed[&callers[2]].info.nonce, 1);
    assert_eq!(
        committed[&callers[2]].info.balance,
        U256::from(FUNDS + pool * 10 - used * 10) - back + credits[2].1
    );
    for (raw, &(sender, refund)) in earlier.iter().zip(&credits) {
        assert!(!refund.is_zero());
        assert_eq!(
            committed[&sender].info.balance,
            U256::from(FUNDS - (raw.gas_used().unwrap() + PREPAID) * 10) + refund
        );
    }

    // The engine deleted the entries the joiner took, though it was rejected.
    let stored = RefCell::new(StateDb::new(committed));
    let mut list = join::Trigger::list(&stored, CalleeId::new(contract, [0x11, 0x22, 0x33, 0x44]));
    assert_eq!(list.length().unwrap(), 2);
    assert!((0..2).all(|index| list.get_at(index).unwrap().is_none()));
}

#[test]
fn deposit_triggers_from_one_sender_enter_the_list_by_their_index() {
    let factory = factory();
    let contract = Address::repeat_byte(0x99);
    let origin = Address::repeat_byte(0x11);
    let selector = [0x11, 0x22, 0x33, 0x44];
    // Stops.
    let fallback = Arc::new(StateDb::new(EvmState::from_iter([(
        contract,
        account(0, Bytes::from_static(&[0x00])),
    )])));
    let config = ParaBlockConfig {
        env: env(Address::repeat_byte(0x88)),
        ctx: OpBlockExecutionCtx::default(),
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    // Deposits from one sender all have nonce 0, as a Multiprocessor run's jobs do.
    let deposit = |index: u64| {
        let tx = OpTxEnvelope::from(TxDeposit {
            from: origin,
            to: TxKind::Call(contract),
            gas_limit: 100_000,
            input: Bytes::copy_from_slice(&selector),
            ..Default::default()
        });
        let mut job = Job::new(
            ID::new(0, index),
            (
                ArcologyTx::from_recovered_tx(&tx, origin),
                Recovered { tx, signer: origin },
            ),
        );
        job.meta.trigger_prepaid_gas = 20_000;
        JobSequence {
            jobs: vec![job],
            nonce_offsets: Vec::new(),
        }
    };
    let mut generation = Generation {
        deferred: Default::default(),
        sequences: vec![deposit(0), deposit(1)],
    };
    generation.assign_ids(0);
    let (raws, state) = generation
        .run(
            &factory,
            &config,
            &pool,
            &mut ConflictDetector::new(vec![Box::new(set::Expansion::new())]),
            block_state(fallback),
            &runner(&factory),
        )
        .unwrap();
    assert!(
        raws.iter()
            .all(|raw| raw.verdict.decision == CommitDecision::Accepted)
    );

    let stored = RefCell::new(StateDb::new(state.into_inner()));
    let mut list = join::Trigger::list(&stored, CalleeId::new(contract, selector));
    let mut entries = (0..list.length().unwrap())
        .filter_map(|index| list.get_at(index).unwrap())
        .collect::<Vec<_>>();
    entries.sort_by_key(|(key, _)| key.nonce);
    assert_eq!(
        entries,
        [0, 1].map(|nonce| (
            join::SenderNonce {
                sender: origin,
                nonce
            },
            0
        ))
    );
}

#[test]
fn a_call_whose_gas_limit_is_below_its_prepayment_fails_as_joiner_or_trigger() {
    let caller = Address::repeat_byte(0x11);
    let factory = factory();
    let fallback = StateDb::new(EvmState::from_iter([(
        caller,
        account(FUNDS, Bytes::new()),
    )]));
    for in_join_phase in [true, false] {
        let evm = factory.evm_factory().create_evm_with_inspector(
            StateDb::with_fallback(
                StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
                Some(&fallback),
            ),
            env(Address::repeat_byte(0x88)),
            Recorder::new(0),
        );
        let mut executor = factory.create_executor(evm, OpBlockExecutionCtx::default());
        // The call's gas limit is 100_000.
        let mut call = call(0, caller, Address::repeat_byte(0x99), 0);
        call.meta.trigger_prepaid_gas = 100_001;
        call.meta.in_join_phase = in_join_phase;
        let mut outcome = call.run(&mut executor);
        let error = outcome
            .result_and_state()
            .as_ref()
            .err()
            .expect("the prepayment check fails")
            .to_string();
        assert!(error.contains("gas not enough to prepay for the join phase"));
    }
}

#[test]
fn a_reverted_trigger_gets_its_prepayment_back_in_its_own_transaction() {
    let factory = factory();
    let contract = Address::repeat_byte(0x99);
    let caller = Address::repeat_byte(0x11);
    let mut state = EvmState::from_iter([(caller, account(FUNDS, Bytes::new()))]);
    // Reverts.
    state.insert(
        contract,
        account(0, Bytes::from_static(&[0x60, 0, 0x60, 0, 0xfd])),
    );
    let fallback = Arc::new(StateDb::new(state));
    let config = ParaBlockConfig {
        env: env(Address::repeat_byte(0x88)),
        ctx: OpBlockExecutionCtx::default(),
    };
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap(),
    );
    let mut trigger = call(0, caller, contract, 0);
    trigger.meta.trigger_prepaid_gas = 20_000;
    let mut generation = Generation {
        deferred: Default::default(),
        sequences: vec![JobSequence {
            jobs: vec![trigger],
            nonce_offsets: Vec::new(),
        }],
    };
    generation.assign_ids(0);
    let (mut outcomes, committed) = generation
        .run(
            &factory,
            &config,
            &pool,
            &mut ConflictDetector::new(vec![Box::new(set::Expansion::new())]),
            block_state(fallback),
            &runner(&factory),
        )
        .map(|(raws, state)| (raws, state.into_inner()))
        .unwrap();

    let executed = outcomes[0].result_and_state().as_ref().unwrap();
    assert!(!executed.result.is_success());
    let used = executed.result.tx_gas_used();
    // It paid only its gas: its result state and the block state agree.
    let paid = U256::from(FUNDS - used * 10);
    assert_eq!(executed.state[&caller].info.balance, paid);
    assert_eq!(committed[&caller].info.balance, paid);
}
