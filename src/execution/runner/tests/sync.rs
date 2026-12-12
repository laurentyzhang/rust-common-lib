use super::*;
use crate::execution::{ArcologyBlockExecutorFactory, ArcologyTx, CallRouter, CrdtSlot, StateDb};
use crate::store::committer::PersistentStoreCommitter;
use crate::store::persistent::{ByWeight, PersistentStore, PhysicalStoreCacheCommitter};
use crate::store::{LocalMdbxCommitter, LocalMdbxStore};
use alloy_evm::revm::{
    DatabaseRef,
    state::{Account, AccountInfo, EvmState},
};
use alloy_evm::{EvmEnv, FromRecoveredTx, RecoveredTx};
use alloy_op_evm::block::OpAlloyReceiptBuilder;
use alloy_op_hardforks::OpChainHardforks;
use alloy_primitives::{Address, Signature, TxKind, U256};
use op_alloy::consensus::{OpReceiptEnvelope, OpTxEnvelope, OpTypedTransaction};
use op_revm::OpSpecId;
use op_revm::constants::{BASE_FEE_RECIPIENT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT};
use reth_trie::root::state_root_unhashed;
use reth_trie::{EMPTY_ROOT_HASH, TrieAccount};
use std::sync::Arc;

const FUNDS: u64 = 10_000_000;
const BENEFICIARY: Address = Address::repeat_byte(0x88);

/// A transaction with its signer, as the executor takes it.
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

/// The address `tag` repeated, ending in `index`.
fn address(tag: u8, index: u8) -> Address {
    let mut bytes = [tag; 20];
    bytes[19] = index;
    Address::from(bytes)
}

/// A transfer of `value` from `caller`, at `nonce`, to `to`.
fn transfer(caller: Address, nonce: u64, to: Address, value: u64) -> (ArcologyTx, Recovered) {
    let mut typed = OpTypedTransaction::Legacy(Default::default());
    let OpTypedTransaction::Legacy(tx) = &mut typed else {
        unreachable!()
    };
    tx.nonce = nonce;
    tx.to = TxKind::Call(to);
    tx.value = U256::from(value);
    tx.gas_limit = 21_000;
    tx.gas_price = 10;
    let tx = OpTxEnvelope::new_unhashed(typed, Signature::new(U256::from(1), U256::from(1), false));
    (
        ArcologyTx::from_recovered_tx(&tx, caller),
        Recovered { tx, signer: caller },
    )
}

/// The block env of block `number`.
fn env(number: u64) -> EvmEnv<OpSpecId> {
    let mut env: EvmEnv<OpSpecId> = EvmEnv::default();
    env.cfg_env.spec = OpSpecId::REGOLITH;
    env.block_env.number = U256::from(number);
    env.block_env.timestamp = U256::from(1_700_000_000 + number);
    env.block_env.beneficiary = BENEFICIARY;
    env.block_env.basefee = 3;
    env.block_env.gas_limit = 1_000_000;
    env
}

/// Leaves the receipts' cumulative gas alone; the test checks state.
fn ignore_cumulative(_: &mut OpReceiptEnvelope, _: u64) {}

#[test]
fn a_runner_commits_blocks_to_mdbx_and_the_cache_with_their_state_root() {
    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let store = Arc::new(<PersistentStore>::new(
        1 << 20,
        64,
        ByWeight,
        Default::default(),
        Some(mdbx.clone()),
    ));
    let mut committer = PersistentStoreCommitter::default();
    committer.register(Box::new(PhysicalStoreCacheCommitter::<CrdtSlot>::new(
        store,
    )));
    committer.register(Box::new(LocalMdbxCommitter::<CrdtSlot>::new(
        mdbx.clone(),
        1 << 20,
        64,
    )));
    let mut runner = SyncBlockRunner {
        factory: ArcologyBlockExecutorFactory::new(
            OpAlloyReceiptBuilder::default(),
            OpChainHardforks::op_mainnet(),
            ArcologyEvmFactory::try_new(CallRouter::new()).unwrap(),
        ),
        pool: Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
        ),
        set_cumulative: ignore_cumulative,
        planner: planner::Greedy::new(StateDb::default(), Default::default()),
        committer,
    };

    // Batch 0 funds 20 senders.
    let senders: Vec<Address> = (0..20).map(|index| address(0xaa, index)).collect();
    let genesis = senders.iter().map(|&sender| {
        let funded = Account::from(AccountInfo {
            balance: U256::from(FUNDS),
            ..Default::default()
        });
        (sender, funded)
    });
    runner.committer.buffer(0, EvmState::from_iter(genesis));
    runner.commit_block(vec![0]).unwrap();

    // Blocks 1 and 2 each send from every sender to a new recipient; block 2 updates the trie
    // block 1 stored, over about 60 accounts.
    let mut recipients = Vec::new();
    for (block, tag) in [(1, 0xbb), (2, 0xcc)] {
        let config = ParaBlockConfig {
            env: env(block),
            ctx: OpBlockExecutionCtx::default(),
        };
        let to: Vec<Address> = (0..20).map(|index| address(tag, index)).collect();
        let transactions = senders
            .iter()
            .zip(&to)
            .enumerate()
            .map(|(index, (&sender, &to))| transfer(sender, block - 1, to, 1_000 + index as u64));
        let (results, root) = runner.run(&config, transactions).unwrap();
        assert_eq!(results.len(), 20);
        assert!(
            results
                .iter()
                .all(|result| result.gas_used() == Some(21_000))
        );
        for (index, &to) in to.iter().enumerate() {
            let received = mdbx.basic_ref(to).unwrap().unwrap().balance;
            assert_eq!(received, U256::from(1_000 + index as u64));
        }
        for &sender in &senders {
            assert_eq!(mdbx.basic_ref(sender).unwrap().unwrap().nonce, block);
        }
        // The vaults the transfers touched without paying them stay absent (EIP-161).
        for vault in [L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT] {
            assert_eq!(mdbx.basic_ref(vault).unwrap(), None);
        }
        recipients.extend(to);

        // The cache equals MDBX, and the root is the one alloy-trie computes from MDBX's accounts.
        let addresses = senders.iter().chain(&recipients).copied().chain([
            BENEFICIARY,
            BASE_FEE_RECIPIENT,
            L1_FEE_RECIPIENT,
            OPERATOR_FEE_RECIPIENT,
        ]);
        let mut accounts = Vec::new();
        for address in addresses {
            let stored = mdbx.basic_ref(address).unwrap();
            assert_eq!(
                runner
                    .committer
                    .reader()
                    .unwrap()
                    .basic_ref(address)
                    .unwrap(),
                stored
            );
            if let Some(info) = stored {
                let account = TrieAccount {
                    nonce: info.nonce,
                    balance: info.balance,
                    storage_root: EMPTY_ROOT_HASH,
                    code_hash: info.code_hash,
                };
                accounts.push((address, account));
            }
        }
        assert_eq!(root, Some(state_root_unhashed(accounts)));
    }
}

#[test]
fn a_runner_starts_from_a_genesis_file() {
    use crate::orchestrator::resolver::CommitDecision;
    use alloy_evm::revm::{primitives::KECCAK_EMPTY, state::Bytecode};
    use alloy_primitives::{Bytes, address, keccak256};
    use reth_trie::root::storage_root_unhashed;

    const SEQUENCER_FEE_VAULT: Address = address!("0x4200000000000000000000000000000000000011");
    let (alice, bob) = (address(0xaa, 0), address(0xaa, 1));
    let contract = address(0x31, 0);
    let empty = address(0x77, 0);
    // The contract stores calldata word 1 at the slot word 0 names; each fee vault holds a STOP.
    let store_code = "0x602035600035550000";
    let genesis = format!(
        r#"{{
            "config": {{ "chainId": 901 }},
            "alloc": {{
                "{alice}": {{ "balance": "0x989680" }},
                "{bob}": {{ "balance": "0x989680" }},
                "{contract}": {{
                    "balance": "0x0",
                    "nonce": "0x1",
                    "code": "{store_code}",
                    "storage": {{
                        "0x0000000000000000000000000000000000000000000000000000000000000001":
                        "0x0000000000000000000000000000000000000000000000000000000000000064"
                    }}
                }},
                "{SEQUENCER_FEE_VAULT}": {{ "balance": "0x0", "code": "0x00" }},
                "{BASE_FEE_RECIPIENT}": {{ "balance": "0x0", "code": "0x00" }},
                "{L1_FEE_RECIPIENT}": {{ "balance": "0x0", "code": "0x00" }},
                "{OPERATOR_FEE_RECIPIENT}": {{ "balance": "0x0", "code": "0x00" }},
                "{empty}": {{ "balance": "0x0" }}
            }}
        }}"#
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("genesis.json");
    std::fs::write(&path, genesis).unwrap();

    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path().join("db")).unwrap());
    let store = Arc::new(<PersistentStore>::new(
        1 << 20,
        64,
        ByWeight,
        Default::default(),
        Some(mdbx.clone()),
    ));
    let mut committer = PersistentStoreCommitter::default();
    committer.register(Box::new(PhysicalStoreCacheCommitter::<CrdtSlot>::new(
        store,
    )));
    committer.register(Box::new(LocalMdbxCommitter::<CrdtSlot>::new(
        mdbx.clone(),
        1 << 20,
        64,
    )));
    let mut runner = SyncBlockRunner {
        factory: ArcologyBlockExecutorFactory::new(
            OpAlloyReceiptBuilder::default(),
            OpChainHardforks::op_mainnet(),
            ArcologyEvmFactory::try_new(CallRouter::new()).unwrap(),
        ),
        pool: Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
        ),
        set_cumulative: ignore_cumulative,
        planner: planner::Greedy::new(StateDb::default(), Default::default()),
        committer,
    };

    // The genesis root is the one alloy-trie computes for the non-empty accounts of the file.
    let root = runner.genesis(&path).unwrap().unwrap();
    let store_hash = keccak256(Bytes::from_static(&[
        0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, 0x00,
    ]));
    let vault_hash = Bytecode::new_raw(Bytes::from_static(&[0x00])).hash_slow();
    let account = |nonce: u64, balance: u64, storage_root, code_hash| TrieAccount {
        nonce,
        balance: U256::from(balance),
        storage_root,
        code_hash,
    };
    let slots = storage_root_unhashed([(U256::from(1).into(), U256::from(100))]);
    let mut accounts = vec![
        (alice, account(0, 10_000_000, EMPTY_ROOT_HASH, KECCAK_EMPTY)),
        (bob, account(0, 10_000_000, EMPTY_ROOT_HASH, KECCAK_EMPTY)),
        (contract, account(1, 0, slots, store_hash)),
    ];
    for vault in [
        SEQUENCER_FEE_VAULT,
        BASE_FEE_RECIPIENT,
        L1_FEE_RECIPIENT,
        OPERATOR_FEE_RECIPIENT,
    ] {
        accounts.push((vault, account(0, 0, EMPTY_ROOT_HASH, vault_hash)));
    }
    assert_eq!(root, state_root_unhashed(accounts));
    assert_eq!(
        mdbx.storage_ref(contract, U256::from(1)).unwrap(),
        U256::from(100)
    );
    assert_eq!(mdbx.basic_ref(empty).unwrap(), None);

    // Block 1 pays the vaults different fees, a transfer's and a contract call's; both are
    // accepted, and the sequencer vault collects its share.
    let mut env = env(1);
    env.block_env.beneficiary = SEQUENCER_FEE_VAULT;
    let config = ParaBlockConfig {
        env,
        ctx: OpBlockExecutionCtx::default(),
    };
    // Bob's call stores 7 at slot 2, with the gas a storage write needs.
    let mut typed = OpTypedTransaction::Legacy(Default::default());
    let OpTypedTransaction::Legacy(tx) = &mut typed else {
        unreachable!()
    };
    tx.to = TxKind::Call(contract);
    tx.gas_limit = 100_000;
    tx.gas_price = 10;
    tx.input = [
        U256::from(2).to_be_bytes::<32>(),
        U256::from(7).to_be_bytes::<32>(),
    ]
    .concat()
    .into();
    let tx = OpTxEnvelope::new_unhashed(typed, Signature::new(U256::from(1), U256::from(1), false));
    let call = (
        ArcologyTx::from_recovered_tx(&tx, bob),
        Recovered { tx, signer: bob },
    );
    let transactions = [transfer(alice, 0, address(0xbb, 0), 1_000), call];
    let (results, root) = runner.run(&config, transactions).unwrap();
    assert_ne!(results[0].gas_used(), results[1].gas_used());
    assert!(
        results
            .iter()
            .all(|result| result.verdict.decision == CommitDecision::Accepted)
    );
    assert!(root.is_some());
    assert!(
        mdbx.basic_ref(SEQUENCER_FEE_VAULT)
            .unwrap()
            .unwrap()
            .balance
            > U256::ZERO
    );
    assert_eq!(
        mdbx.storage_ref(contract, U256::from(2)).unwrap(),
        U256::from(7)
    );
}

#[test]
fn concurrent_payments_to_a_new_address_both_land() {
    use crate::orchestrator::resolver::CommitDecision;

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let store = Arc::new(<PersistentStore>::new(
        1 << 20,
        64,
        ByWeight,
        Default::default(),
        Some(mdbx.clone()),
    ));
    let mut committer = PersistentStoreCommitter::default();
    committer.register(Box::new(PhysicalStoreCacheCommitter::<CrdtSlot>::new(
        store,
    )));
    committer.register(Box::new(LocalMdbxCommitter::<CrdtSlot>::new(
        mdbx.clone(),
        1 << 20,
        64,
    )));
    let mut runner = SyncBlockRunner {
        factory: ArcologyBlockExecutorFactory::new(
            OpAlloyReceiptBuilder::default(),
            OpChainHardforks::op_mainnet(),
            ArcologyEvmFactory::try_new(CallRouter::new()).unwrap(),
        ),
        pool: Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
        ),
        set_cumulative: ignore_cumulative,
        planner: planner::Greedy::new(StateDb::default(), Default::default()),
        committer,
    };
    let (alice, bob, fresh) = (address(0xaa, 0), address(0xaa, 1), address(0xdd, 0));
    let funded = || {
        Account::from(AccountInfo {
            balance: U256::from(FUNDS),
            ..Default::default()
        })
    };
    let genesis = [alice, bob, BENEFICIARY, BASE_FEE_RECIPIENT].map(|address| (address, funded()));
    runner.committer.buffer(0, EvmState::from_iter(genesis));
    runner.commit_block(vec![0]).unwrap();

    // Both pay the same new address, different amounts, in one block: balance credits are deltas,
    // so they merge instead of conflicting as two creations.
    let config = ParaBlockConfig {
        env: env(1),
        ctx: OpBlockExecutionCtx::default(),
    };
    let transactions = [
        transfer(alice, 0, fresh, 1_000),
        transfer(bob, 0, fresh, 2_000),
    ];
    let (results, _) = runner.run(&config, transactions).unwrap();
    assert!(
        results
            .iter()
            .all(|result| result.verdict.decision == CommitDecision::Accepted)
    );
    assert_eq!(
        mdbx.basic_ref(fresh).unwrap().unwrap().balance,
        U256::from(3_000)
    );
    assert_eq!(
        runner
            .committer
            .reader()
            .unwrap()
            .basic_ref(fresh)
            .unwrap()
            .unwrap()
            .balance,
        U256::from(3_000)
    );
}

#[test]
fn parallel_calls_share_their_join_work() {
    use crate::orchestrator::meta::{self, MetaFieldId};
    use crate::orchestrator::resolver::CommitDecision;
    use alloy_evm::revm::state::{Bytecode, EvmStorageSlot};
    use alloy_primitives::Bytes;

    const PREPAID: u64 = 50_000;
    const SELECTOR: [u8; 4] = [0x11, 0x22, 0x33, 0x44];
    // Stores 1 in slot 1 when the word after the selector is non-zero, else just stops.
    let code = Bytecode::new_raw(Bytes::from_static(&[
        0x60, 0x04, 0x35, 0x15, 0x60, 0x0d, 0x57, 0x60, 0x01, 0x60, 0x01, 0x55, 0x00, 0x5b, 0x00,
    ]));
    let contract = address(0xcc, 0);
    let mut joinable = Account::from(AccountInfo {
        code_hash: code.hash_slow(),
        code: Some(code),
        nonce: 1,
        ..Default::default()
    });
    joinable.mark_touch();
    joinable.storage.insert(
        MetaFieldId::TriggerPrepaidGas.slot(contract, SELECTOR, 0),
        EvmStorageSlot::new_changed(
            U256::ZERO,
            meta::Codec::encode_u64(PREPAID),
            Default::default(),
        ),
    );

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let store = Arc::new(<PersistentStore>::new(
        1 << 20,
        64,
        ByWeight,
        Default::default(),
        Some(mdbx.clone()),
    ));
    let mut committer = PersistentStoreCommitter::default();
    committer.register(Box::new(PhysicalStoreCacheCommitter::<CrdtSlot>::new(
        store,
    )));
    committer.register(Box::new(LocalMdbxCommitter::<CrdtSlot>::new(
        mdbx.clone(),
        1 << 20,
        64,
    )));
    let mut runner = SyncBlockRunner {
        factory: ArcologyBlockExecutorFactory::new(
            OpAlloyReceiptBuilder::default(),
            OpChainHardforks::op_mainnet(),
            ArcologyEvmFactory::try_new(CallRouter::new()).unwrap(),
        ),
        pool: Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
        ),
        set_cumulative: ignore_cumulative,
        planner: planner::Greedy::new(
            StateDb::new(EvmState::from_iter([(contract, joinable.clone())])),
            Default::default(),
        ),
        committer,
    };
    let senders = [address(0xaa, 0), address(0xaa, 1), address(0xaa, 2)];
    let funded = || {
        let mut account = Account::from(AccountInfo {
            balance: U256::from(FUNDS),
            ..Default::default()
        });
        account.mark_touch();
        account
    };
    let mut genesis = EvmState::from_iter(
        [
            senders[0],
            senders[1],
            senders[2],
            BENEFICIARY,
            BASE_FEE_RECIPIENT,
        ]
        .map(|address| (address, funded())),
    );
    genesis.insert(contract, joinable);
    runner.committer.buffer(0, genesis);
    runner.commit_block(vec![0]).unwrap();

    // Three calls to the joinable function; the last one, the join call, stores a slot.
    let call = |caller: Address, word: u8| {
        let mut typed = OpTypedTransaction::Legacy(Default::default());
        let OpTypedTransaction::Legacy(tx) = &mut typed else {
            unreachable!()
        };
        tx.to = TxKind::Call(contract);
        tx.gas_limit = 150_000;
        tx.gas_price = 10;
        let mut input = SELECTOR.to_vec();
        input.extend_from_slice(&U256::from(word).to_be_bytes::<32>());
        tx.input = input.into();
        let tx =
            OpTxEnvelope::new_unhashed(typed, Signature::new(U256::from(1), U256::from(1), false));
        (
            ArcologyTx::from_recovered_tx(&tx, caller),
            Recovered { tx, signer: caller },
        )
    };
    let config = ParaBlockConfig {
        env: env(1),
        ctx: OpBlockExecutionCtx::default(),
    };
    let (mut results, _) = runner
        .run(
            &config,
            [
                call(senders[0], 0),
                call(senders[1], 0),
                call(senders[2], 1),
            ],
        )
        .unwrap();

    let mut gas = Vec::new();
    for result in &mut results {
        assert_eq!(result.verdict.decision, CommitDecision::Accepted);
        let id = result.id;
        let executed = result.result_and_state().as_ref().unwrap();
        assert!(executed.result.is_success());
        gas.push((id.global, id.generation, executed.result.tx_gas_used()));
    }
    gas.sort_unstable();
    // The two parallel calls, then their joiner in the next generation.
    let [(0, 0, fork), (1, 0, other), (2, 1, joined)] = gas[..] else {
        panic!("unexpected layout {gas:?}");
    };
    assert_eq!(fork, other);
    let work = joined - fork;
    assert!(work > 0 && work <= 2 * PREPAID);

    // The join caller's own gas and the pool burned together; what they left unused goes back to
    // the three callers in proportion to their gas prices, a third each.
    let share = U256::from((150_000 + 2 * PREPAID - joined) * 10) / U256::from(3);
    let balance = |address| mdbx.basic_ref(address).unwrap().unwrap_or_default().balance;
    let funds = U256::from(FUNDS);
    for sender in &senders[..2] {
        assert_eq!(
            balance(*sender),
            funds - U256::from((fork + PREPAID) * 10) + share
        );
    }
    assert_eq!(
        balance(senders[2]),
        funds + U256::from(2 * PREPAID * 10) - U256::from(joined * 10) - share * U256::from(2)
    );
    // Every debit was matched by credits: the senders and fee recipients hold what they started with.
    let held = [
        senders[0],
        senders[1],
        senders[2],
        BENEFICIARY,
        BASE_FEE_RECIPIENT,
    ]
    .into_iter()
    .fold(U256::ZERO, |sum, address| sum + balance(address));
    assert_eq!(held, funds * U256::from(5));
}
