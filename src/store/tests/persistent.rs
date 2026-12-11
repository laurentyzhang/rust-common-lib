use crate::store;
use std::collections::HashMap;

use super::*;
use crate::crdt::Crdt;
use crate::crdt::collections::SetDelta;
use crate::execution::CrdtSlot;
use crate::execution::set::{
    KeyCodec, Property, Set,
    property::{Cached, Persistent},
};
use alloy_evm::revm::state::{Account, AccountInfo, EvmStorageSlot};
use quick_cache::UnitWeighter;
use std::sync::Arc;

struct MapStore(HashMap<u64, u64>);

/// Loads a `u64` entry as the store holds it.
impl<DB: PhysicalStore<u64, u64>> Loadable<DB> for u64 {
    type Key = u64;

    /// Returns the store's value as is.
    fn load(store: &DB, key: &u64) -> Result<Option<u64>, store::Error> {
        store.get(key)
    }
}

impl PhysicalStore<u64, u64> for MapStore {
    fn get(&self, key: &u64) -> Result<Option<u64>, store::Error> {
        Ok(self.0.get(key).copied())
    }
}

#[test]
fn consuming_and_rebuilding_cached_store_preserves_cache_and_fallback() {
    let mut fallback = Arc::new(MapStore(HashMap::from([(1, 10)])));
    let store = PersistentStore::<_, _, UnitWeighter, unsync::DefaultLifecycle<_, _>>::new(
        4,
        64,
        UnitWeighter,
        Default::default(),
        Some(fallback.clone()),
    );

    assert_eq!(store.get_with(&1, |value| *value), Ok(Some(10)));
    let cache = store.into_cache();

    Arc::get_mut(&mut fallback).unwrap().0.insert(2, 20);
    let store = PersistentStore::from_cache(cache, Some(fallback.clone()));

    assert_eq!(store.get_with(&1, |value| *value), Ok(Some(10)));
    assert_eq!(store.get_with(&2, |value| *value), Ok(Some(20)));
}

const OWNER: Address = Address::repeat_byte(0x11);
const SET: [u8; 6] = [1; 6];

/// The store: OWNER exists and holds SET as the list 10 → 20.
fn store() -> StateDb {
    let mut account = Account::from(AccountInfo {
        balance: U256::from(1),
        ..Default::default()
    });
    let slot = |value: u64| EvmStorageSlot::new(U256::from(value), Default::default());
    account.storage.insert(KeyCodec::length(SET), slot(2));
    account.storage.insert(KeyCodec::head(SET), slot(10));
    account.storage.insert(KeyCodec::tail(SET), slot(20));
    account.storage.insert(
        KeyCodec::element(Property::Persistent(Persistent::Node), SET, U256::from(10)),
        slot(20),
    );
    StateDb::new(EvmState::from_iter([(OWNER, account)]))
}

/// Runs a batch over the cache that inserts or removes `element` in SET; its changes are pending
/// deltas over the committed Set.
fn batch(cache: &PersistentStore, insert: bool, element: u64) -> EvmState {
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
        Set::new(&storage, OWNER, SET)
            .add_delta(&SetDelta {
                added,
                removed,
                place_holder: std::marker::PhantomData,
            })
            .unwrap();
    }
    block_db.into_inner()
}

/// Returns the keys of SET's cache entry by property, and the value of each.
fn cached_set(cache: &PersistentStore) -> Vec<(Property, U256)> {
    cache
        .get_with(&CacheKey::Set(OWNER, SET), |value| match value {
            CacheVal::Set(slots) => slots
                .iter()
                .filter_map(|(&key, slot)| {
                    KeyCodec::decode(key).map(|(_, property, _)| (property, slot.present_value))
                })
                .collect(),
            _ => Vec::new(),
        })
        .unwrap()
        .unwrap()
}

#[test]
fn the_cache_commits_deltas_into_its_index_without_holes() {
    let store = store();
    let mut committer =
        PhysicalStoreCacheCommitter::<CrdtSlot>::new(Arc::new(<PersistentStore>::new(
            1 << 20,
            64,
            ByWeight,
            Default::default(),
            Some(Arc::new(store)),
        )));
    let read = |committer: &PhysicalStoreCacheCommitter<CrdtSlot>, key: U256| {
        committer.reader().unwrap().storage_ref(OWNER, key).unwrap()
    };
    let index = KeyCodec::delta(Property::Cached(Cached::Index), SET);
    let position = |element: u64| {
        KeyCodec::element(Property::Cached(Cached::Position), SET, U256::from(element))
    };

    // Batch 1 removes 10.
    let first = batch(&committer.reader().unwrap(), false, 10);
    committer.buffer(1, first);
    committer.stage(vec![1]).unwrap();
    committer.commit().unwrap();
    committer.flush(true).unwrap();
    // The index is rebuilt without the hole, and the deltas are gone.
    assert_eq!(read(&committer, KeyCodec::length(SET)), U256::from(1));
    assert_eq!(read(&committer, index.key(0).unwrap()), U256::from(32));
    assert_eq!(read(&committer, index.key(1).unwrap()), U256::from(20));
    assert_eq!(read(&committer, position(20)), U256::from(1));
    assert_eq!(read(&committer, position(10)), U256::ZERO);
    assert!(
        cached_set(&committer.reader().unwrap())
            .iter()
            .all(|(property, _)| {
                matches!(
                    property,
                    Property::Persistent(Persistent::Length)
                        | Property::Cached(Cached::Index)
                        | Property::Cached(Cached::Position)
                        | Property::Cached(Cached::Indexed)
                )
            })
    );

    // A block consensus rejects is prepared and discarded: the cache stays as it was.
    let discarded = batch(&committer.reader().unwrap(), true, 30);
    committer.buffer(2, discarded);
    committer.commit().unwrap();
    committer.flush(false).unwrap();
    assert_eq!(read(&committer, KeyCodec::length(SET)), U256::from(1));
    assert_eq!(read(&committer, position(30)), U256::ZERO);

    // Batches 3 and 4 run against the same base and both add: each element lands once, in batch
    // order.
    let third = batch(&committer.reader().unwrap(), true, 30);
    let fourth = batch(&committer.reader().unwrap(), true, 40);
    committer.buffer(3, third);
    committer.buffer(4, fourth);
    committer.stage(vec![3, 4]).unwrap();
    committer.commit().unwrap();
    committer.flush(true).unwrap();
    assert_eq!(read(&committer, KeyCodec::length(SET)), U256::from(3));
    for (at, element) in [(1, 20), (2, 30), (3, 40)] {
        assert_eq!(
            read(&committer, index.key(at).unwrap()),
            U256::from(element)
        );
        assert_eq!(read(&committer, position(element)), U256::from(at));
    }
}

#[test]
fn a_write_skips_sets_the_cache_does_not_hold() {
    let store = store();
    let mut cache = <PersistentStore>::new(
        1 << 20,
        1,
        ByWeight,
        Default::default(),
        Some(Arc::new(store)),
    );
    let cached = |cache: &PersistentStore, key: &CacheKey| cache.shards[0].contains_key(key);
    let length = KeyCodec::length(SET);

    // An entry not cached is skipped, a Set or a plain slot alike: it loads from the store.
    let mut account = Account::from(AccountInfo::default());
    account.storage.insert(
        length,
        EvmStorageSlot::new(U256::from(2), Default::default()),
    );
    account.storage.insert(
        U256::from(100),
        EvmStorageSlot::new(U256::from(7), Default::default()),
    );
    cache
        .write(entries(EvmState::from_iter([(OWNER, account)])))
        .unwrap();
    assert!(!cached(&cache, &CacheKey::Set(OWNER, SET)));
    assert!(!cached(&cache, &CacheKey::Slot(OWNER, U256::from(100))));

    // Its next read expands the whole Set from the store.
    assert_eq!(
        cache.storage_ref(OWNER, KeyCodec::indexed(SET)).unwrap(),
        U256::from(1)
    );
    assert_eq!(cache.storage_ref(OWNER, length).unwrap(), U256::from(2));
}

#[test]
fn a_scalar_delta_reads_as_zero_and_is_never_loaded() {
    use crate::execution::scalar;
    use crate::namespace::Namespace;

    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::U256, U256::from(9)));
    // A store that still holds a delta, as one written before deltas stopped reaching it.
    let mut account = Account::from(AccountInfo {
        balance: U256::from(1),
        ..Default::default()
    });
    let slot = |value: u64| EvmStorageSlot::new(U256::from(value), Default::default());
    account.storage.insert(slots.pos_delta, slot(5));
    account.storage.insert(slots.value, slot(3));
    let store = StateDb::new(EvmState::from_iter([(OWNER, account)]));
    let cache = Arc::new(<PersistentStore>::new(
        1 << 20,
        1,
        ByWeight,
        Default::default(),
        Some(Arc::new(store)),
    ));

    assert_eq!(
        cache.storage_ref(OWNER, slots.pos_delta).unwrap(),
        U256::ZERO
    );
    assert_eq!(
        cache.storage_ref(OWNER, slots.value).unwrap(),
        U256::from(3)
    );
    let held = |key: U256| {
        cache
            .held_with(&CacheKey::Slot(OWNER, key), |_| ())
            .is_some()
    };
    assert!(!held(slots.pos_delta));
    assert!(held(slots.value));
}

#[test]
fn a_flush_merges_what_readers_loaded_into_the_cache() {
    let mut committer =
        PhysicalStoreCacheCommitter::<CrdtSlot>::new(Arc::new(<PersistentStore>::new(
            1 << 20,
            1,
            ByWeight,
            Default::default(),
            Some(Arc::new(store())),
        )));
    let key = CacheKey::Set(OWNER, SET);

    // A read loads SET into the layer, not the cache.
    let reader = committer.reader().unwrap();
    assert_eq!(
        reader.storage_ref(OWNER, KeyCodec::length(SET)).unwrap(),
        U256::from(2)
    );
    assert!(!reader.shards[0].contains_key(&key));
    drop(reader);

    // A flush, even of a rejected block, moves it into the cache and empties the layer.
    committer.commit().unwrap();
    committer.flush(false).unwrap();
    let reader = committer.reader().unwrap();
    assert!(reader.shards[0].contains_key(&key));
    assert_eq!(reader.loaded.held_with(&key, |_| ()), None);
}

#[test]
fn a_flush_fails_while_a_reader_holds_the_cache() {
    let mut committer =
        PhysicalStoreCacheCommitter::<CrdtSlot>::new(Arc::new(<PersistentStore>::new(
            1 << 20,
            1,
            ByWeight,
            Default::default(),
            Some(Arc::new(store())),
        )));
    let reader = committer.reader().unwrap();

    committer.commit().unwrap();
    assert!(committer.flush(false).is_err());
    drop(reader);
    committer.commit().unwrap();
    assert!(committer.flush(false).is_ok());
}

#[test]
fn the_cache_commits_a_prune_as_the_blocks_additions_alone() {
    let mut committer =
        PhysicalStoreCacheCommitter::<CrdtSlot>::new(Arc::new(<PersistentStore>::new(
            1 << 20,
            64,
            ByWeight,
            Default::default(),
            Some(Arc::new(store())),
        )));
    // The block prunes 10 and 20, then adds 30 and 10.
    let cache = committer.reader().unwrap();
    let mut block_db = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::add_balance_nonce_deltas),
        Some(&*cache),
    );
    {
        let storage = std::cell::RefCell::new(&mut block_db);
        let mut set = Set::new(&storage, OWNER, SET);
        assert!(set.prune().unwrap());
        set.add_delta(&SetDelta {
            added: vec![U256::from(30), U256::from(10)],
            removed: Vec::new(),
            place_holder: std::marker::PhantomData,
        })
        .unwrap();
    }
    let changes = block_db.into_inner();
    drop(cache);
    committer.buffer(1, changes);
    committer.stage(vec![1]).unwrap();
    committer.commit().unwrap();
    committer.flush(true).unwrap();

    let cache = committer.reader().unwrap();
    let read = |key: U256| cache.storage_ref(OWNER, key).unwrap();
    let index = KeyCodec::delta(Property::Cached(Cached::Index), SET);
    assert_eq!(read(KeyCodec::length(SET)), U256::from(2));
    for (at, element) in [(1, 30), (2, 10), (0, 20)] {
        let position =
            KeyCodec::element(Property::Cached(Cached::Position), SET, U256::from(element));
        assert_eq!(read(position), U256::from(at));
        if at > 0 {
            assert_eq!(read(index.key(at).unwrap()), U256::from(element));
        }
    }
}
