use super::*;
use crate::crdt::{self, Crdt, collections::SetDelta, state::DeltaOp};
use crate::execution::CrdtSlot;
use crate::execution::evm::state::{StateDb, StateOverlay};
use crate::execution::set::{KeyCodec, Layout, Set, layout::Persistent};
use crate::execution::{Recorder, scalar};
use crate::namespace::Namespace;
use crate::store::committer::PersistentStoreCommitter;
use crate::store::persistent::{ByWeight, PersistentStore, PhysicalStoreCacheCommitter};
use crate::store::traits::Committer;
use crate::store::{LocalMdbxCommitter, LocalMdbxStore};
use alloy_evm::revm::{
    DatabaseRef,
    state::{Account, AccountInfo, Bytecode, EvmState, EvmStorageSlot},
};
use alloy_primitives::{Address, I256, U256};
use reth_primitives_traits::Account as RethAccount;
use reth_trie::AccountProof;
use reth_trie::proof::Proof;
use reth_trie_db::DatabaseProof;

use crate::execution::{
    ArcologyBlockExecutorFactory, ArcologyEvmFactory, ArcologyTx, CallRouter, ParaBlockConfig,
    SyncBlockRunner,
};
use crate::orchestrator::{planner, resolver::CommitDecision};
use alloy_evm::{EvmEnv, FromRecoveredTx, RecoveredTx};
use alloy_op_evm::{OpBlockExecutionCtx, block::OpAlloyReceiptBuilder};
use alloy_op_hardforks::OpChainHardforks;
use alloy_primitives::{Bytes, Signature, TxKind};
use op_alloy::consensus::{OpReceiptEnvelope, OpTxEnvelope, OpTypedTransaction};
use op_revm::OpSpecId;
use std::sync::Arc;

const SET: [u8; 7] = [0, 1, 1, 1, 1, 1, 1];

/// Reads `address`'s proof for `slots` from what MDBX holds now.
fn prove(mdbx: &LocalMdbxStore, address: Address, slots: &[U256]) -> AccountProof {
    let tx = mdbx.db.tx().unwrap();
    let slots: Vec<B256> = slots.iter().map(|&slot| B256::from(slot)).collect();
    Proof::from_tx(&tx).account_proof(address, &slots).unwrap()
}

#[test]
fn proofs_of_native_and_crdt_slots_verify_against_the_root() {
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
    let commit = |committer: &mut PersistentStoreCommitter, batch: u64, changes: EvmState| {
        committer.buffer(batch, changes);
        committer.stage(vec![batch]).unwrap();
        let root = committer.commit().unwrap().unwrap();
        committer.flush(true).unwrap();
        root
    };
    // Runs `f` over the store as one batch and returns its changes.
    let run = |cache: &PersistentStore, f: &dyn Fn(&mut StateDb<&PersistentStore>)| {
        let mut db = StateDb::with_fallback(
            StateOverlay::new(EvmState::default(), StateOverlay::add_balance_nonce_deltas),
            Some(cache),
        );
        f(&mut db);
        db.into_inner()
    };
    let alice = Address::repeat_byte(0x11);
    let owner = Address::repeat_byte(0x22);
    let code = Bytecode::new_raw(vec![0x60, 0x00].into());
    let slot = |original: u64, present: u64| {
        EvmStorageSlot::new_changed(
            U256::from(original),
            U256::from(present),
            Default::default(),
        )
    };
    let u256 = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::U256, U256::from(9)));
    let i256 = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::I256, U256::from(9)));
    let node = |element: u64| {
        KeyCodec::element(
            Layout::Persistent(Persistent::Node),
            SET,
            U256::from(element),
        )
    };

    // Batch 1, native: an account with a balance and nonce, and a contract with code and two slots.
    let mut eoa = Account::from(AccountInfo {
        balance: U256::from(5),
        nonce: 2,
        ..Default::default()
    });
    eoa.mark_touch();
    let mut contract = Account::from(AccountInfo {
        nonce: 1,
        code_hash: code.hash_slow(),
        code: Some(code.clone()),
        ..Default::default()
    });
    contract.mark_touch();
    contract.storage.insert(U256::from(1), slot(0, 10));
    contract.storage.insert(U256::from(2), slot(0, 20));
    let first = commit(
        &mut committer,
        1,
        EvmState::from_iter([(alice, eoa), (owner, contract)]),
    );

    // Batch 2, CRDT under the contract: a Set of 10, 20 and 30, and the bounds of a U256 and an
    // I256 scalar.
    let crdt_init = run(&committer.reader().unwrap(), &|db| {
        let storage = std::cell::RefCell::new(&mut *db);
        Set::new(&storage, owner, SET)
            .add_delta(&SetDelta {
                added: [10, 20, 30].map(U256::from).to_vec(),
                removed: Vec::new(),
                place_holder: std::marker::PhantomData,
            })
            .unwrap();
        drop(storage);
        let bounds = crdt::Scalar::<U256> {
            min: U256::from(10),
            max: U256::from(100),
            ..Default::default()
        };
        u256.store(db, owner, &bounds, &mut Recorder::new(0))
            .unwrap();
        let bounds = crdt::Scalar::<I256> {
            min: I256::try_from(-50).unwrap(),
            max: I256::try_from(50).unwrap(),
            ..Default::default()
        };
        i256.store(db, owner, &bounds, &mut Recorder::new(0))
            .unwrap();
    });
    commit(&mut committer, 2, crdt_init);

    // Batch 3 changes every type: native slot 1 to 11 and slot 2 cleared, the Set loses 20 and
    // gains 40, the U256 scalar adds 5 and the I256 one subtracts 7.
    let mut native = run(&committer.reader().unwrap(), &|_| {});
    let mut updated = Account::from(AccountInfo {
        nonce: 1,
        code_hash: code.hash_slow(),
        code: Some(code.clone()),
        ..Default::default()
    });
    updated.mark_touch();
    updated.storage.insert(U256::from(1), slot(10, 11));
    updated.storage.insert(U256::from(2), slot(20, 0));
    native.insert(owner, updated);
    commit(&mut committer, 3, native);
    let crdt_update = run(&committer.reader().unwrap(), &|db| {
        let storage = std::cell::RefCell::new(&mut *db);
        Set::new(&storage, owner, SET)
            .add_delta(&SetDelta {
                added: vec![U256::from(40)],
                removed: vec![U256::from(20)],
                place_holder: std::marker::PhantomData,
            })
            .unwrap();
        drop(storage);
        let (mut state, _) = u256.load::<U256, _>(db, owner).unwrap();
        state.delta = Some(DeltaOp::Add(U256::from(5)));
        u256.store(db, owner, &state, &mut Recorder::new(0))
            .unwrap();
        let (mut state, _) = i256.load::<I256, _>(db, owner).unwrap();
        state.delta = Some(DeltaOp::Sub(U256::from(7)));
        i256.store(db, owner, &state, &mut Recorder::new(0))
            .unwrap();
    });
    let root = commit(&mut committer, 4, crdt_update);
    assert_ne!(root, first);

    // The contract's proof covers every slot each type keeps in MDBX, including cleared ones.
    let keys = [
        U256::from(1),
        U256::from(2),
        KeyCodec::span(SET),
        KeyCodec::head(SET),
        KeyCodec::tail(SET),
        node(10),
        node(20),
        node(30),
        node(40),
        u256.min,
        u256.max,
        u256.value,
        u256.pos_delta,
        u256.neg_delta,
        i256.min,
        i256.max,
        i256.value,
        i256.pos_delta,
        i256.neg_delta,
    ];
    let proof = prove(&mdbx, owner, &keys);
    proof.verify(root).unwrap();
    assert_eq!(
        proof.info,
        Some(RethAccount {
            nonce: 1,
            balance: U256::ZERO,
            bytecode_hash: Some(code.hash_slow()),
        })
    );
    // Each proved value is what MDBX stores for that slot.
    for (key, storage) in keys.iter().zip(&proof.storage_proofs) {
        assert_eq!(storage.value, mdbx.storage_ref(owner, *key).unwrap());
    }
    let proved =
        |key: U256| proof.storage_proofs[keys.iter().position(|&k| k == key).unwrap()].value;
    assert_eq!(proved(U256::from(1)), U256::from(11));
    assert_eq!(proved(U256::from(2)), U256::ZERO);
    assert_eq!(proved(KeyCodec::span(SET)), U256::from(3));
    assert_eq!(proved(node(20)), U256::ZERO);
    assert_eq!(proved(u256.value), U256::from(5));
    assert_eq!(proved(u256.pos_delta), U256::ZERO);
    assert_eq!(proved(i256.neg_delta), U256::ZERO);

    // The proved scalar slots decode to the values the batches left.
    let store = committer.reader().unwrap();
    let mut db = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::add_balance_nonce_deltas),
        Some(&*store),
    );
    let (state, _) = u256.load::<U256, _>(&mut db, owner).unwrap();
    assert_eq!(
        (state.value, state.min, state.max),
        (U256::from(5), U256::from(10), U256::from(100))
    );
    let (state, _) = i256.load::<I256, _>(&mut db, owner).unwrap();
    assert_eq!(state.value, I256::try_from(-7).unwrap());
    assert_eq!(proved(i256.value), state.value.into_raw());

    // The account's proof, and the absence of one never written, verify as well.
    let proof_of_alice = prove(&mdbx, alice, &[]);
    proof_of_alice.verify(root).unwrap();
    assert_eq!(
        proof_of_alice.info,
        Some(RethAccount {
            nonce: 2,
            balance: U256::from(5),
            bytecode_hash: None,
        })
    );
    let absent = prove(&mdbx, Address::repeat_byte(0x99), &[U256::from(1)]);
    absent.verify(root).unwrap();
    assert_eq!(absent.info, None);

    // A changed value, or an older root, fails verification.
    let mut forged = proof.clone();
    forged.storage_proofs[0].value += U256::from(1);
    assert!(forged.verify(root).is_err());
    let mut forged = proof_of_alice.clone();
    forged.info.as_mut().unwrap().balance += U256::from(1);
    assert!(forged.verify(root).is_err());
    assert!(proof.verify(first).is_err());
}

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

/// A call from `caller`, at `nonce`, sending `value` to `to` with `input`.
fn call(
    caller: Address,
    nonce: u64,
    to: Address,
    value: u64,
    input: Bytes,
) -> (ArcologyTx, Recovered) {
    let mut typed = OpTypedTransaction::Legacy(Default::default());
    let OpTypedTransaction::Legacy(tx) = &mut typed else {
        unreachable!()
    };
    tx.nonce = nonce;
    tx.to = TxKind::Call(to);
    tx.value = U256::from(value);
    tx.input = input;
    tx.gas_limit = 100_000;
    tx.gas_price = 10;
    let tx = OpTxEnvelope::new_unhashed(typed, Signature::new(U256::from(1), U256::from(1), false));
    (
        ArcologyTx::from_recovered_tx(&tx, caller),
        Recovered { tx, signer: caller },
    )
}

/// Calldata asking the store contract to set `slot` to `value`.
fn set_slot(slot: u64, value: u64) -> Bytes {
    [
        U256::from(slot).to_be_bytes::<32>(),
        U256::from(value).to_be_bytes::<32>(),
    ]
    .concat()
    .into()
}

/// The block env of block `number`.
fn env(number: u64) -> EvmEnv<OpSpecId> {
    let mut env: EvmEnv<OpSpecId> = EvmEnv::default();
    env.cfg_env.spec = OpSpecId::REGOLITH;
    env.block_env.number = U256::from(number);
    env.block_env.timestamp = U256::from(1_700_000_000 + number);
    env.block_env.beneficiary = Address::repeat_byte(0x88);
    env.block_env.basefee = 3;
    env.block_env.gas_limit = 1_000_000;
    env
}

/// Leaves the receipts' cumulative gas alone; the test checks state.
fn ignore_cumulative(_: &mut OpReceiptEnvelope, _: u64) {}

#[test]
fn proofs_verify_across_two_blocks_that_rewrite_slots() {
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

    // Batch 0: three funded senders, the fee recipients, and a contract storing calldata word 1 at
    // the slot calldata word 0 names (PUSH1 32 CALLDATALOAD PUSH1 0 CALLDATALOAD SSTORE STOP).
    // The fee recipients exist, as on a live chain.
    let senders = [0x11, 0x12, 0x13].map(Address::repeat_byte);
    let bob = Address::repeat_byte(0x21);
    let contract = Address::repeat_byte(0x31);
    let code = Bytecode::new_raw(Bytes::from_static(&[
        0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00,
    ]));
    let funded = |balance: u64| {
        Account::from(AccountInfo {
            balance: U256::from(balance),
            ..Default::default()
        })
    };
    let mut genesis = EvmState::from_iter(senders.map(|sender| (sender, funded(10_000_000))));
    for recipient in [
        Address::repeat_byte(0x88),
        op_revm::constants::BASE_FEE_RECIPIENT,
    ] {
        genesis.insert(recipient, funded(1));
    }
    genesis.insert(
        contract,
        Account::from(AccountInfo {
            nonce: 1,
            code_hash: code.hash_slow(),
            code: Some(code.clone()),
            ..Default::default()
        }),
    );
    runner.committer.buffer(0, EvmState::from_iter(genesis));
    let genesis_root = runner.commit_block(vec![0]).unwrap().unwrap();

    // Each block: every sender stores one slot of the contract, and the first also pays bob.
    // Block 2 rewrites slot 1, clears slot 2, leaves slot 3 and adds slot 4.
    let blocks = [
        (1, [(1, 100), (2, 200), (3, 300)], [100, 200, 300, 0]),
        (2, [(1, 111), (2, 0), (4, 400)], [111, 0, 300, 400]),
    ];
    let keys = [1, 2, 3, 4].map(U256::from);
    let mut roots = vec![genesis_root];
    let mut proofs = Vec::new();
    for (block, writes, expected) in blocks {
        let config = ParaBlockConfig {
            env: env(block),
            ctx: OpBlockExecutionCtx::default(),
        };
        // The first sender sends two transactions a block, the others one.
        let nonce = |index: usize| {
            if index == 0 {
                2 * (block - 1)
            } else {
                block - 1
            }
        };
        let mut transactions: Vec<_> = senders
            .iter()
            .zip(writes)
            .enumerate()
            .map(|(index, (&sender, (slot, value)))| {
                call(sender, nonce(index), contract, 0, set_slot(slot, value))
            })
            .collect();
        transactions.push(call(senders[0], nonce(0) + 1, bob, 1_000, Bytes::new()));
        let (results, root) = runner.run(&config, transactions).unwrap();
        assert_eq!(results.len(), 4);
        assert!(
            results
                .iter()
                .all(|result| result.verdict.decision == CommitDecision::Accepted)
        );
        let root = root.unwrap();
        assert!(!roots.contains(&root));

        // The contract's slots verify against this block's root, rewritten and cleared ones
        // included, and the cache holds what MDBX holds.
        let proof = prove(&mdbx, contract, &keys);
        proof.verify(root).unwrap();
        for ((key, storage), value) in keys.iter().zip(&proof.storage_proofs).zip(expected) {
            assert_eq!(storage.value, U256::from(value));
            assert_eq!(
                runner
                    .committer
                    .reader()
                    .unwrap()
                    .storage_ref(contract, *key)
                    .unwrap(),
                U256::from(value)
            );
        }
        assert_eq!(proof.info.unwrap().bytecode_hash, Some(code.hash_slow()));

        // Every sender's and bob's account verifies too, with the nonces and balance the
        // block left.
        for (index, &sender) in senders.iter().enumerate() {
            let proof = prove(&mdbx, sender, &[]);
            proof.verify(root).unwrap();
            let sent = if index == 0 { 2 * block } else { block };
            assert_eq!(proof.info.unwrap().nonce, sent);
        }
        let proof_of_bob = prove(&mdbx, bob, &[]);
        proof_of_bob.verify(root).unwrap();
        assert_eq!(
            proof_of_bob.info.unwrap().balance,
            U256::from(1_000 * block)
        );

        // A proof from an earlier block no longer verifies against this root.
        for (earlier, earlier_root) in proofs.iter().zip(&roots[1..]) {
            let earlier: &AccountProof = earlier;
            earlier.verify(*earlier_root).unwrap();
            assert!(earlier.verify(root).is_err());
        }
        roots.push(root);
        proofs.push(proof);
    }
}

/// Two transactions add to the same zero-based scalar in one block: both land and the value is
/// their sum. A later pair whose sum breaks the upper bound loses one transaction. After each
/// block, the scalar's slots verify against the root and the cache holds what MDBX holds.
#[test]
fn concurrent_adds_to_a_zero_based_scalar_land_within_the_bounds() {
    use crate::execution::{ApiAddress, IU256, U256Handler};
    use alloy_sol_types::SolCall;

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
    let api = ApiAddress::U256.address();
    let mut router = CallRouter::new();
    router.register(api, U256Handler).unwrap();
    let mut runner = SyncBlockRunner {
        factory: ArcologyBlockExecutorFactory::new(
            OpAlloyReceiptBuilder::default(),
            OpChainHardforks::op_mainnet(),
            ArcologyEvmFactory::try_new(router).unwrap(),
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

    // Batch 0: two funded senders, the fee recipients, and a contract that forwards its calldata
    // to the U256 API, so the scalar lives in the contract's storage: CALLDATACOPY the input,
    // CALL the API with it, and revert if that call failed.
    let (alice, bob) = (Address::repeat_byte(0x11), Address::repeat_byte(0x12));
    let contract = Address::repeat_byte(0x31);
    let mut forward = vec![
        0x36, 0x60, 0x00, 0x60, 0x00, 0x37, // CALLDATACOPY(0, 0, CALLDATASIZE)
        0x60, 0x00, 0x60, 0x00, 0x36, 0x60, 0x00, 0x60, 0x00, // out 0/0, in 0/size, value 0
        0x73, // PUSH20 api
    ];
    forward.extend_from_slice(api.as_slice());
    forward.extend_from_slice(&[
        0x5a, 0xf1, // CALL(GAS, ...)
        0x60, 0x2e, 0x57, // JUMPI to the STOP on success
        0x60, 0x00, 0x60, 0x00, 0xfd, // REVERT(0, 0)
        0x5b, 0x00, // JUMPDEST STOP
    ]);
    let code = Bytecode::new_raw(Bytes::from(forward));
    let funded = |balance: u64| {
        Account::from(AccountInfo {
            balance: U256::from(balance),
            ..Default::default()
        })
    };
    let mut genesis = EvmState::from_iter([alice, bob].map(|sender| (sender, funded(10_000_000))));
    for recipient in [
        Address::repeat_byte(0x88),
        op_revm::constants::BASE_FEE_RECIPIENT,
    ] {
        genesis.insert(recipient, funded(1));
    }
    genesis.insert(
        contract,
        Account::from(AccountInfo {
            nonce: 1,
            code_hash: code.hash_slow(),
            code: Some(code),
            ..Default::default()
        }),
    );
    runner.committer.buffer(0, genesis);
    runner.commit_block(vec![0]).unwrap();

    let key = scalar::KeyCodec::encode(
        Namespace::U256,
        scalar::Flag::User,
        2,
        Address::with_last_byte(7),
    );
    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::U256, key));
    let fields = [
        slots.min,
        slots.max,
        slots.value,
        slots.pos_delta,
        slots.neg_delta,
    ];
    let init = IU256::initCall {
        key: key.into(),
        min: U256::ZERO,
        max: U256::from(100),
    };
    let add = |delta: u64| {
        Bytes::from(
            IU256::addCall {
                key: key.into(),
                delta: U256::from(delta),
            }
            .abi_encode(),
        )
    };
    // (block, transactions, accepted count, the scalar's min, max, value and deltas after it)
    let blocks = [
        (
            1,
            vec![call(alice, 0, contract, 0, init.abi_encode().into())],
            1,
            [0, 100, 0, 0, 0],
        ),
        // The value is still 0: both adds create its slot, and they commute.
        (
            2,
            vec![
                call(alice, 1, contract, 0, add(3)),
                call(bob, 0, contract, 0, add(5)),
            ],
            2,
            [0, 100, 8, 0, 0],
        ),
        // 8 + 60 + 60 breaks the bound of 100, so one add is rejected.
        (
            3,
            vec![
                call(alice, 2, contract, 0, add(60)),
                call(bob, 1, contract, 0, add(60)),
            ],
            1,
            [0, 100, 68, 0, 0],
        ),
    ];
    for (block, transactions, accepted, expected) in blocks {
        let config = ParaBlockConfig {
            env: env(block),
            ctx: OpBlockExecutionCtx::default(),
        };
        let (results, root) = runner.run(&config, transactions).unwrap();
        assert_eq!(
            results
                .iter()
                .filter(|result| result.verdict.decision == CommitDecision::Accepted)
                .count(),
            accepted,
            "block {block}"
        );

        let proof = prove(&mdbx, contract, &fields);
        proof.verify(root.unwrap()).unwrap();
        for ((field, storage), value) in fields.iter().zip(&proof.storage_proofs).zip(expected) {
            assert_eq!(storage.value, U256::from(value), "block {block}");
            assert_eq!(
                runner
                    .committer
                    .reader()
                    .unwrap()
                    .storage_ref(contract, *field)
                    .unwrap(),
                U256::from(value),
                "block {block}"
            );
        }
    }
}
