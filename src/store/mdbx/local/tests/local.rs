use super::*;
use crate::execution::CrdtSlot;
use crate::store::persistent::{ByWeight, PersistentStore};
use crate::store::traits::Committer;
use alloy_evm::revm::{
    primitives::KECCAK_EMPTY,
    state::{AccountInfo, Bytecode},
};
use alloy_primitives::{Address, B256, U256};
use std::sync::Arc;

#[test]
fn mdbx_state_serves_the_cache_with_sets_expanded() {
    use crate::execution::set::{
        KeyCodec, Property,
        property::{Cached, Persistent},
    };
    use alloy_evm::revm::state::{Account, EvmStorageSlot};

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let owner = Address::repeat_byte(0x11);
    let set = [1u8; 6];
    let code = Bytecode::new_raw(vec![0x60, 0x00].into());
    let mut account = Account::from(AccountInfo {
        balance: U256::from(5),
        nonce: 2,
        code_hash: code.hash_slow(),
        account_id: None,
        code: Some(code.clone()),
    });
    // The store holds SET compact, as the list 10 → 20.
    let slot = |value: u64| EvmStorageSlot::new(U256::from(value), Default::default());
    account.storage.insert(KeyCodec::length(set), slot(2));
    account.storage.insert(KeyCodec::head(set), slot(10));
    account.storage.insert(KeyCodec::tail(set), slot(20));
    account.storage.insert(
        KeyCodec::element(Property::Persistent(Persistent::Node), set, U256::from(10)),
        slot(20),
    );
    let state = EvmState::from_iter([(owner, account)]);
    let (_, prepared) = mdbx
        .prepare(encode(&state).collect(), &mut Revealed::new())
        .unwrap();
    mdbx.write(&prepared).unwrap();

    let cache = Arc::new(<PersistentStore>::new(
        1 << 20,
        8,
        ByWeight,
        Default::default(),
        Some(mdbx.clone()),
    ));
    let info = cache.basic_ref(owner).unwrap().unwrap();
    assert_eq!(
        (info.balance, info.nonce, info.code_hash),
        (U256::from(5), 2, code.hash_slow())
    );
    assert_eq!(
        cache
            .code_by_hash_ref(code.hash_slow())
            .unwrap()
            .original_bytes(),
        code.original_bytes()
    );
    // The cache reads SET expanded.
    assert_eq!(
        cache.storage_ref(owner, KeyCodec::indexed(set)).unwrap(),
        U256::from(1)
    );
    let position = KeyCodec::element(Property::Cached(Cached::Position), set, U256::from(20));
    assert_eq!(cache.storage_ref(owner, position).unwrap(), U256::from(2));
}

#[test]
fn mdbx_state_replaces_and_deletes_slots() {
    use alloy_evm::revm::state::{Account, EvmStorageSlot};

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let owner = Address::repeat_byte(0x22);
    let mut committer = LocalMdbxCommitter::<CrdtSlot>::new(mdbx.clone(), 1 << 20, 64);
    let mut batch = 0;
    let mut write = |key: u64, value: u64| {
        let mut account = Account::from(AccountInfo::default());
        account.storage.insert(
            U256::from(key),
            EvmStorageSlot::new(U256::from(value), Default::default()),
        );
        batch += 1;
        committer.buffer(batch, EvmState::from_iter([(owner, account)]));
        committer.stage(vec![batch]).unwrap();
        committer.commit().unwrap();
        committer.flush(true).unwrap();
    };

    write(1, 7);
    write(2, 8);
    write(1, 9);
    write(1, 0);
    assert_eq!(mdbx.storage_ref(owner, U256::from(1)).unwrap(), U256::ZERO);
    assert_eq!(
        mdbx.storage_ref(owner, U256::from(2)).unwrap(),
        U256::from(8)
    );
}

#[test]
fn committers_apply_accepted_batches_to_mdbx_and_the_cache() {
    use crate::crdt::{Crdt, collections::SetDelta};
    use crate::execution::evm::state::{StateDb, StateOverlay};
    use crate::execution::set::{
        KeyCodec, Property, Set,
        property::{Cached, Persistent},
    };
    use crate::store::committer::PersistentStoreCommitter;
    use crate::store::persistent::PhysicalStoreCacheCommitter;
    use alloy_evm::revm::state::{Account, EvmStorageSlot};

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let owner = Address::repeat_byte(0x33);
    let set = [1u8; 6];
    let node = |element: u64| {
        KeyCodec::element(
            Property::Persistent(Persistent::Node),
            set,
            U256::from(element),
        )
    };

    // MDBX starts with SET as the list 10 → 20.
    let mut account = Account::from(AccountInfo {
        balance: U256::from(1),
        ..Default::default()
    });
    let slot = |value: u64| EvmStorageSlot::new(U256::from(value), Default::default());
    account.storage.insert(KeyCodec::length(set), slot(2));
    account.storage.insert(KeyCodec::head(set), slot(10));
    account.storage.insert(KeyCodec::tail(set), slot(20));
    account.storage.insert(node(10), slot(20));
    let state = EvmState::from_iter([(owner, account)]);
    let (_, prepared) = mdbx
        .prepare(encode(&state).collect(), &mut Revealed::new())
        .unwrap();
    mdbx.write(&prepared).unwrap();

    // The cache's committer and MDBX's are registered together, get the same batches and flush in
    // parallel.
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
    let run = |cache: &PersistentStore, insert: bool, element: u64| {
        let mut block_db = StateDb::with_fallback(
            StateOverlay::new(EvmState::default(), StateOverlay::add_balance_nonce_deltas),
            Some(cache),
        );
        let element = vec![U256::from(element)];
        let (added, removed) = match insert {
            true => (element, Vec::new()),
            false => (Vec::new(), element),
        };
        {
            let storage = std::cell::RefCell::new(&mut block_db);
            Set::new(&storage, owner, set)
                .add_delta(&SetDelta {
                    added,
                    removed,
                    place_holder: std::marker::PhantomData,
                })
                .unwrap();
        }
        block_db.into_inner()
    };
    let commit = |committer: &mut PersistentStoreCommitter,
                  batches: Vec<(u64, EvmState)>,
                  accepted: Vec<u64>| {
        for (batch, changes) in batches {
            committer.buffer(batch, changes);
        }
        committer.stage(accepted).unwrap();
        committer.commit().unwrap();
        committer.flush(true).unwrap();
    };
    let stored = |key: U256| mdbx.storage_ref(owner, key).unwrap();
    let cached = |cache: &PersistentStore, key: U256| cache.storage_ref(owner, key).unwrap();

    // Batch 1 removes 20: MDBX holds the list 10.
    let first = run(&committer.reader().unwrap(), false, 20);
    commit(&mut committer, vec![(1, first)], vec![1]);
    assert_eq!(stored(KeyCodec::head(set)), U256::from(10));
    assert_eq!(stored(KeyCodec::tail(set)), U256::from(10));
    assert_eq!(stored(node(10)), U256::ZERO);
    assert_eq!(stored(KeyCodec::indexed(set)), U256::ZERO);
    assert_eq!(stored(KeyCodec::length(set)), U256::from(1));
    assert_eq!(
        cached(&committer.reader().unwrap(), KeyCodec::length(set)),
        U256::from(1)
    );

    // Batch 3 adds 20 back: MDBX holds 10 → 20 again.
    let third = run(&committer.reader().unwrap(), true, 20);
    commit(&mut committer, vec![(3, third)], vec![3]);
    assert_eq!(stored(node(10)), U256::from(20));
    assert_eq!(stored(KeyCodec::tail(set)), U256::from(20));
    assert_eq!(stored(KeyCodec::length(set)), U256::from(2));
    assert_eq!(
        cached(&committer.reader().unwrap(), KeyCodec::length(set)),
        U256::from(2)
    );

    // Batches 4 and 5 run against the same base and both add; a cache that never read SET skips
    // it and loads it whole from MDBX afterwards.
    let cold_store = Arc::new(<PersistentStore>::new(
        1 << 20,
        64,
        ByWeight,
        Default::default(),
        Some(mdbx.clone()),
    ));
    let mut cold = PhysicalStoreCacheCommitter::<CrdtSlot>::new(cold_store);
    let fourth = run(&committer.reader().unwrap(), true, 40);
    let fifth = run(&committer.reader().unwrap(), true, 50);
    for (batch, changes) in [(4, &fourth), (5, &fifth)] {
        cold.buffer(batch, changes.clone());
    }
    commit(&mut committer, vec![(4, fourth), (5, fifth)], vec![4, 5]);
    cold.stage(vec![4, 5]).unwrap();
    cold.commit().unwrap();
    cold.flush(true).unwrap();
    for (element, successor) in [(10, 20), (20, 40), (40, 50)] {
        assert_eq!(stored(node(element)), U256::from(successor));
    }
    assert_eq!(stored(KeyCodec::tail(set)), U256::from(50));
    assert_eq!(stored(KeyCodec::length(set)), U256::from(4));
    for cache in [committer.reader().unwrap(), cold.reader().unwrap()] {
        assert_eq!(cached(&cache, KeyCodec::length(set)), U256::from(4));
        for (at, element) in [(1, 10), (2, 20), (3, 40), (4, 50)] {
            let position =
                KeyCodec::element(Property::Cached(Cached::Position), set, U256::from(element));
            assert_eq!(cached(&cache, position), U256::from(at));
        }
    }

    // Batch 6 prunes the Set, then adds 60 and 20: MDBX holds 60 → 20 and no other link.
    let sixth = {
        let cache = committer.reader().unwrap();
        let mut block_db = StateDb::with_fallback(
            StateOverlay::new(EvmState::default(), StateOverlay::add_balance_nonce_deltas),
            Some(&*cache),
        );
        {
            let storage = std::cell::RefCell::new(&mut block_db);
            let mut pruned = Set::new(&storage, owner, set);
            assert!(pruned.prune().unwrap());
            pruned
                .add_delta(&SetDelta {
                    added: vec![U256::from(60), U256::from(20)],
                    removed: Vec::new(),
                    place_holder: std::marker::PhantomData,
                })
                .unwrap();
        }
        block_db.into_inner()
    };
    commit(&mut committer, vec![(6, sixth)], vec![6]);
    assert_eq!(stored(KeyCodec::head(set)), U256::from(60));
    assert_eq!(stored(KeyCodec::tail(set)), U256::from(20));
    assert_eq!(stored(KeyCodec::length(set)), U256::from(2));
    for (element, successor) in [(60, 20), (20, 0), (10, 0), (40, 0), (50, 0)] {
        assert_eq!(stored(node(element)), U256::from(successor));
    }
    assert_eq!(stored(KeyCodec::committed(set)), U256::ZERO);
    let cache = committer.reader().unwrap();
    for (at, element) in [(1, 60), (2, 20), (0, 10), (0, 40), (0, 50)] {
        let position =
            KeyCodec::element(Property::Cached(Cached::Position), set, U256::from(element));
        assert_eq!(cached(&cache, position), U256::from(at));
    }
}

#[test]
fn an_account_created_over_a_funded_address_loads_its_slots_from_mdbx() {
    use crate::store::committer::PersistentStoreCommitter;
    use crate::store::persistent::PhysicalStoreCacheCommitter;
    use alloy_evm::revm::state::{Account, EvmStorageSlot};

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let owner = Address::repeat_byte(0x44);
    let key = U256::from(1);

    // The address holds a balance before any contract is deployed there, and the cache reads it.
    let funded = Account::from(AccountInfo {
        balance: U256::from(5),
        ..Default::default()
    });
    let (_, prepared) = mdbx
        .prepare(
            encode(&EvmState::from_iter([(owner, funded)])).collect(),
            &mut Revealed::new(),
        )
        .unwrap();
    mdbx.write(&prepared).unwrap();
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
    assert!(
        committer
            .reader()
            .unwrap()
            .basic_ref(owner)
            .unwrap()
            .is_some()
    );

    // A block creates a contract there whose constructor writes the slot.
    let mut created = Account::from(AccountInfo {
        balance: U256::from(5),
        ..Default::default()
    });
    created.mark_created();
    created.mark_touch();
    created.storage.insert(
        key,
        EvmStorageSlot::new_changed(U256::ZERO, U256::from(7), Default::default()),
    );
    let changes = EvmState::from_iter([(owner, created)]);
    committer.buffer(1, changes);
    committer.stage(vec![1]).unwrap();
    committer.commit().unwrap();
    committer.flush(true).unwrap();

    // Later reads load the slot from MDBX instead of treating the account as created.
    assert_eq!(mdbx.storage_ref(owner, key).unwrap(), U256::from(7));
    assert_eq!(
        committer.reader().unwrap().storage_ref(owner, key).unwrap(),
        U256::from(7)
    );
}

#[test]
fn committers_fold_scalar_deltas_and_keep_bounds() {
    use crate::crdt::{self, state::DeltaOp};
    use crate::execution::evm::state::{StateDb, StateOverlay};
    use crate::execution::{Recorder, scalar};
    use crate::namespace::Namespace;
    use crate::store::committer::PersistentStoreCommitter;
    use crate::store::persistent::PhysicalStoreCacheCommitter;

    let directory = tempfile::tempdir().unwrap();
    let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
    let owner = Address::repeat_byte(0x55);
    // The owner is a contract, so it is not empty: an empty one would be deleted with its slots.
    let contract = alloy_evm::revm::state::Account::from(AccountInfo {
        nonce: 1,
        ..Default::default()
    });
    let (_, prepared) = mdbx
        .prepare(
            encode(&EvmState::from_iter([(owner, contract)])).collect(),
            &mut Revealed::new(),
        )
        .unwrap();
    mdbx.write(&prepared).unwrap();
    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::U256, U256::from(9)));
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
    let run = |cache: &PersistentStore, f: &dyn Fn(&mut StateDb<&PersistentStore>)| {
        let mut db = StateDb::with_fallback(
            StateOverlay::new(EvmState::default(), StateOverlay::add_balance_nonce_deltas),
            Some(cache),
        );
        f(&mut db);
        db.into_inner()
    };
    let commit = |committer: &mut PersistentStoreCommitter, batch: u64, changes: EvmState| {
        committer.buffer(batch, changes);
        committer.stage(vec![batch]).unwrap();
        committer.commit().unwrap();
        committer.flush(true).unwrap();
    };

    // One block sets the bounds, the next adds 5.
    let init = run(&committer.reader().unwrap(), &|db| {
        let state = crdt::Scalar::<U256> {
            min: U256::from(10),
            max: U256::from(100),
            ..Default::default()
        };
        slots
            .store(db, owner, &state, &mut Recorder::new(0))
            .unwrap();
    });
    commit(&mut committer, 1, init);
    let add = run(&committer.reader().unwrap(), &|db| {
        let (mut state, _) = slots.load::<U256, _>(db, owner).unwrap();
        state.delta = Some(DeltaOp::Add(U256::from(5)));
        slots
            .store(db, owner, &state, &mut Recorder::new(0))
            .unwrap();
    });
    commit(&mut committer, 2, add);

    // The delta folds into Value; the bounds stay; neither store holds a delta.
    for (key, value) in [
        (slots.min, 10),
        (slots.max, 100),
        (slots.value, 5),
        (slots.pos_delta, 0),
        (slots.neg_delta, 0),
    ] {
        assert_eq!(mdbx.storage_ref(owner, key).unwrap(), U256::from(value));
        assert_eq!(
            committer.reader().unwrap().storage_ref(owner, key).unwrap(),
            U256::from(value)
        );
    }
}

#[test]
fn committed_state_root_matches_the_reference_root() {
    use crate::store::committer::PersistentStoreCommitter;
    use crate::store::persistent::PhysicalStoreCacheCommitter;
    use alloy_evm::revm::state::{Account, EvmStorageSlot};
    use reth_trie::TrieAccount;
    use reth_trie::root::{state_root_unhashed, storage_root_unhashed};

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
    let (a, b, c) = (
        Address::repeat_byte(0x61),
        Address::repeat_byte(0x62),
        Address::repeat_byte(0x63),
    );
    // An account with `balance` whose slots change from their original to their present value.
    let account = |balance: u64, slots: &[(u64, u64, u64)]| {
        let mut account = Account::from(AccountInfo {
            balance: U256::from(balance),
            ..Default::default()
        });
        for &(key, original, present) in slots {
            account.storage.insert(
                U256::from(key),
                EvmStorageSlot::new_changed(
                    U256::from(original),
                    U256::from(present),
                    Default::default(),
                ),
            );
        }
        account
    };
    // The root alloy-trie computes for accounts with `balance` and the non-zero `slots`.
    let reference = |accounts: &[(Address, u64, &[(u64, u64)])]| {
        state_root_unhashed(accounts.iter().map(|&(address, balance, slots)| {
            let storage = slots
                .iter()
                .map(|&(key, value)| (B256::from(U256::from(key)), U256::from(value)));
            let account = TrieAccount {
                nonce: 0,
                balance: U256::from(balance),
                storage_root: storage_root_unhashed(storage),
                code_hash: KECCAK_EMPTY,
            };
            (address, account)
        }))
    };
    let mut commit = |batch: u64, changes: EvmState| {
        committer.buffer(batch, changes);
        committer.stage(vec![batch]).unwrap();
        let root = committer.commit().unwrap().unwrap();
        committer.flush(true).unwrap();
        root
    };

    // Batch 1 creates A with two slots and B with none.
    let first = commit(
        1,
        EvmState::from_iter([
            (a, account(1, &[(1, 0, 10), (2, 0, 20)])),
            (b, account(2, &[])),
        ]),
    );
    assert_eq!(
        first,
        reference(&[(a, 1, &[(1, 10), (2, 20)]), (b, 2, &[])])
    );

    // Batch 2 clears A's slot 1, adds slot 3, destroys B and creates C; the trie is updated
    // incrementally from batch 1's nodes.
    let mut destroyed = account(2, &[]);
    destroyed.mark_selfdestruct();
    let second = commit(
        2,
        EvmState::from_iter([
            (a, account(1, &[(1, 10, 0), (3, 0, 30)])),
            (b, destroyed),
            (c, account(3, &[])),
        ]),
    );
    assert_eq!(
        second,
        reference(&[(a, 1, &[(2, 20), (3, 30)]), (c, 3, &[])])
    );
}

#[test]
fn buffered_snapshots_and_discarded_blocks_leave_the_root_unchanged() {
    use alloy_evm::revm::state::{Account, EvmStorageSlot};

    // An account with `balance` whose slots change from their original to their present value.
    let account = |balance: u64, slots: &[(u64, u64, u64)]| {
        let mut account = Account::from(AccountInfo {
            balance: U256::from(balance),
            ..Default::default()
        });
        for &(key, original, present) in slots {
            account.storage.insert(
                U256::from(key),
                EvmStorageSlot::new_changed(
                    U256::from(original),
                    U256::from(present),
                    Default::default(),
                ),
            );
        }
        account
    };
    let (a, b, c) = (
        Address::repeat_byte(0x61),
        Address::repeat_byte(0x62),
        Address::repeat_byte(0x63),
    );
    let base = || {
        EvmState::from_iter([
            (a, account(1, &[(1, 0, 10), (2, 0, 20)])),
            (b, account(2, &[(5, 0, 50)])),
        ])
    };
    // Block 2: A clears slot 1 and adds slot 3; C is created.
    let full = || {
        EvmState::from_iter([
            (a, account(1, &[(1, 10, 0), (3, 0, 30)])),
            (c, account(3, &[(7, 0, 70)])),
        ])
    };
    // Each run commits block 1, then block 2 after the buffer calls `before` makes.
    let run = |before: &dyn Fn(&mut LocalMdbxCommitter<CrdtSlot>)| {
        let directory = tempfile::tempdir().unwrap();
        let mdbx = Arc::new(LocalMdbxStore::open_for_test(directory.path()).unwrap());
        let mut committer = LocalMdbxCommitter::<CrdtSlot>::new(mdbx.clone(), 1 << 20, 64);
        committer.buffer(1, base());
        committer.stage(vec![1]).unwrap();
        committer.commit().unwrap();
        committer.flush(true).unwrap();
        before(&mut committer);
        committer.buffer(2, full());
        committer.stage(vec![2]).unwrap();
        let root = committer.commit().unwrap().unwrap();
        committer.flush(true).unwrap();
        root
    };

    let plain = run(&|_| {});
    let prefetched = run(&|committer| {
        // A block consensus rejects: prepared, then discarded without writing anything.
        committer.buffer(
            2,
            EvmState::from_iter([
                (a, account(1, &[(2, 20, 0)])),
                (b, account(9, &[(5, 50, 0), (6, 0, 60)])),
            ]),
        );
        committer.stage(vec![2]).unwrap();
        committer.commit().unwrap();
        committer.flush(false).unwrap();
        // An earlier generation's snapshot of block 2, replaced by the full changes.
        committer.buffer(2, EvmState::from_iter([(a, account(1, &[(1, 10, 0)]))]));
    });
    assert_eq!(prefetched, plain);
}
