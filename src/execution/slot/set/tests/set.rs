use super::{Applier, Converter, Delta, Indexer, KeyCodec, Pending, Property};
use crate::execution::evm::state::StateOverlay;
use crate::execution::{
    ApiAddress, ApplyDelta, CallInput, CallOutput, CallRouter, CallScheme, EvmStateCommitter,
    FormatConverter, ISet, Recorder, SetHandler, StateDb,
};
use crate::execution::{CrdtSlot, slot::Loaded};
use crate::orchestrator::scheduler::ID;
use crate::store::SlotStore;
use crate::store::{self, concurrent, persistent::CacheKey};
use alloy_evm::{
    EvmInternals,
    revm::{
        Journal,
        context::{BlockEnv, CfgEnv, JournalTr, TxEnv},
        database::EmptyDB,
        state::{AccountStatus, EvmState},
    },
};
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};
use std::collections::BTreeMap;

const OWNER: Address = Address::repeat_byte(0x11);

/// Calls the Set handler as OWNER through the router.
fn invoke(journal: &mut Journal<EmptyDB>, call: &impl SolCall, scheme: CallScheme) -> CallOutput {
    let (block, tx) = (BlockEnv::default(), TxEnv::default());
    let cfg: CfgEnv = CfgEnv::default();
    let data = call.abi_encode();
    let input = CallInput {
        in_join_phase: false,
        caller: OWNER,
        target: ApiAddress::Set.address(),
        code_address: ApiAddress::Set.address(),
        value: U256::ZERO,
        input: &data,
        gas_limit: 500_000,
        scheme,
    };
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::Set.address(), SetHandler)
        .unwrap();
    let mut internals = EvmInternals::new(journal, &block, &cfg, &tx);
    router
        .dispatch(&input, &mut internals, &mut Recorder::new(0))
        .unwrap()
        .unwrap()
}

/// Calls the handler and decodes the given return type.
fn call<T: SolValue + From<<T::SolType as alloy_sol_types::SolType>::RustType>>(
    journal: &mut Journal<EmptyDB>,
    call: &impl SolCall,
) -> T {
    T::abi_decode(&invoke(journal, call, CallScheme::Call).output).unwrap()
}

/// Runs `f` against OWNER's storage through a fresh `EvmInternals` over `journal`.
fn with_internals<R>(
    journal: &mut Journal<EmptyDB>,
    f: impl FnOnce(&mut EvmInternals<'_>) -> R,
) -> R {
    let (block, tx) = (BlockEnv::default(), TxEnv::default());
    let cfg: CfgEnv = CfgEnv::default();
    f(&mut EvmInternals::new(journal, &block, &cfg, &tx))
}

/// Seeds `set` with committed `elements` as the cache delivers them: a linked list (Length, Head,
/// Tail and Node links), expanded.
fn commit(journal: &mut Journal<EmptyDB>, set: B256, elements: &[u64]) {
    let id = KeyCodec::derive_key(set.into());
    with_internals(journal, |internals| {
        let write = |internals: &mut EvmInternals<'_>, key, value| {
            internals.write(OWNER, key, value).unwrap()
        };
        write(internals, KeyCodec::length(id), U256::from(elements.len()));
        write(internals, KeyCodec::head(id), U256::from(elements[0]));
        write(
            internals,
            KeyCodec::tail(id),
            U256::from(*elements.last().unwrap()),
        );
        for pair in elements.windows(2) {
            // A Node of 0 stays empty.
            write(
                internals,
                KeyCodec::element(Property::Node, id, U256::from(pair[0])),
                U256::from(pair[1]),
            );
        }
        Converter::expand(internals, OWNER, KeyCodec::length(id)).unwrap();
    });
}

/// Calls insert or remove on `set` and returns whether the pending delta changed.
fn stage(journal: &mut Journal<EmptyDB>, set: B256, element: u64, insert: bool) -> bool {
    let element = U256::from(element);
    if insert {
        call::<bool>(journal, &ISet::insertCall { set, element })
    } else {
        call::<bool>(journal, &ISet::removeCall { set, element })
    }
}

/// Returns whether `set` contains `element` through the handler.
fn contains(journal: &mut Journal<EmptyDB>, set: B256, element: u64) -> bool {
    call::<bool>(
        journal,
        &ISet::containsCall {
            set,
            element: U256::from(element),
        },
    )
}

/// Returns the live count of `set` through the handler.
fn length(journal: &mut Journal<EmptyDB>, set: B256) -> U256 {
    call::<U256>(journal, &ISet::lengthCall { set })
}

/// Reads `set`'s live elements in order with `at` through the handler, up to the first position
/// past the end.
fn elements(journal: &mut Journal<EmptyDB>, set: B256) -> Vec<u64> {
    let decode = |output: CallOutput| <(bool, U256)>::abi_decode_params(&output.output).unwrap();
    let mut found = Vec::new();
    loop {
        let index = U256::from(found.len());
        let (live, element) = decode(invoke(
            journal,
            &ISet::atCall { set, index },
            CallScheme::StaticCall,
        ));
        if !live {
            return found;
        }
        found.push(element.to::<u64>());
    }
}

#[test]
fn key_layout_groups_slots_by_set() {
    let set = KeyCodec::derive_key(U256::from(1));
    let element = U256::from(7);
    let key = KeyCodec::element(Property::Node, set, element).to_be_bytes::<32>();

    // [prefix:7][set ID:6][property:1][element hash:16][reserved:2].
    assert_eq!(&key[..4], b"ARCO");
    assert_eq!(&key[7..13], &set);
    assert_eq!(key[13], Property::Node as u8);
    assert_eq!(&key[14..30], &keccak256(element.to_be_bytes::<32>())[..16]);
    assert_eq!((key[30], key[31]), (0, 0));
    assert_eq!(
        KeyCodec::decode(U256::from_be_bytes(key)),
        Some((set, Property::Node, key[14..30].try_into().unwrap()))
    );

    // Log keys carry the index in the 16-byte field.
    let log = KeyCodec::delta(Property::DeltaAdded, set)
        .key(3)
        .unwrap()
        .to_be_bytes::<32>();
    assert_eq!(&log[7..13], &set);
    assert_eq!(log[13], Property::DeltaAdded as u8);
    assert_eq!(&log[14..30], &3u128.to_be_bytes());
    assert_eq!((log[30], log[31]), (0, 0));

    // Undefined properties and non-zero reserved bytes are rejected.
    let mut bad = key;
    bad[13] = 13;
    assert_eq!(KeyCodec::decode(U256::from_be_bytes(bad)), None);
    for reserved in [30, 31] {
        let mut bad = key;
        bad[reserved] = 1;
        assert_eq!(KeyCodec::decode(U256::from_be_bytes(bad)), None);
    }
    assert_ne!(
        KeyCodec::length(set),
        KeyCodec::length(KeyCodec::derive_key(U256::from(2)))
    );
}

#[test]
fn handler_flags_pending_elements_per_set_and_reads_committed_indexes() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let (set, other) = (B256::repeat_byte(1), B256::repeat_byte(2));
    let element = U256::from(7);

    let insert = ISet::insertCall { set, element };
    assert!(
        invoke(&mut journal, &insert, CallScheme::StaticCall)
            .output
            .is_empty()
    );
    assert!(call::<bool>(&mut journal, &insert));

    // The pending insert is visible in its own set only.
    assert!(contains(&mut journal, set, 7));
    assert!(!contains(&mut journal, other, 7));
    assert_eq!(length(&mut journal, set), U256::from(1));
    assert_eq!(length(&mut journal, other), U256::ZERO);
    assert_eq!(elements(&mut journal, set), [7]);
    assert!(elements(&mut journal, other).is_empty());
}

#[test]
fn pending_additions_cancel_and_re_add_at_new_positions() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);

    assert!(stage(&mut journal, set, 7, true));
    assert!(!stage(&mut journal, set, 7, true)); // Already pending.
    assert!(stage(&mut journal, set, 8, true));
    assert!(stage(&mut journal, set, 7, false)); // Cancelled.
    assert!(!stage(&mut journal, set, 7, false)); // Absent: no-op.
    assert!(!contains(&mut journal, set, 7));
    assert_eq!(length(&mut journal, set), U256::from(1));
    assert!(stage(&mut journal, set, 7, true)); // Re-added at a new position.

    // Length and traversal skip the cancelled position.
    assert_eq!(length(&mut journal, set), U256::from(2));
    assert_eq!(elements(&mut journal, set), [8, 7]);

    let id = KeyCodec::derive_key(set.into());
    let delta = with_internals(&mut journal, |internals| {
        Indexer::delta(internals, OWNER, id)
    })
    .unwrap();
    assert_eq!(
        delta.added.slots(),
        &[None, Some(U256::from(8)), Some(U256::from(7))]
    );
    assert!(delta.removed.is_empty());
}

#[test]
fn committed_elements_are_staged_for_removal_and_restored_by_insert() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[9, 10, 11]);
    assert_eq!(elements(&mut journal, set), [9, 10, 11]);

    assert!(!stage(&mut journal, set, 9, true)); // Already committed.
    assert!(stage(&mut journal, set, 9, false));
    assert!(!stage(&mut journal, set, 9, false)); // Already pending removal.
    assert!(stage(&mut journal, set, 11, false));
    assert!(!contains(&mut journal, set, 9));
    assert_eq!(length(&mut journal, set), U256::from(1));
    assert_eq!(elements(&mut journal, set), [10]);

    // Pending additions follow the indexed elements.
    assert!(stage(&mut journal, set, 12, true));
    assert_eq!(elements(&mut journal, set), [10, 12]);

    // Re-inserting only cancels the pending removal.
    assert!(stage(&mut journal, set, 9, true));
    assert!(contains(&mut journal, set, 9));
    assert_eq!(length(&mut journal, set), U256::from(3));
    assert_eq!(elements(&mut journal, set), [9, 10, 12]);

    let id = KeyCodec::derive_key(set.into());
    let delta = with_internals(&mut journal, |internals| {
        Indexer::delta(internals, OWNER, id)
    })
    .unwrap();
    assert_eq!(delta.added.slots(), &[Some(U256::from(12))]);
    assert_eq!(
        delta.removed.iter().copied().collect::<Vec<_>>(),
        [U256::from(11)]
    );
}

#[test]
fn element_zero_is_a_regular_member() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[5, 0, 6]);

    // 5's Node is empty, read as 0 before Tail; absent elements still read as absent.
    assert!(contains(&mut journal, set, 5));
    assert!(contains(&mut journal, set, 0));
    assert!(!contains(&mut journal, set, 4));
    assert_eq!(elements(&mut journal, set), [5, 0, 6]);

    // 0 can be removed and added like any other element.
    assert!(stage(&mut journal, set, 0, false));
    assert_eq!(elements(&mut journal, set), [5, 6]);
    assert!(stage(&mut journal, set, 0, true));
    assert_eq!(elements(&mut journal, set), [5, 0, 6]);
}

#[test]
fn pending_logs_keep_one_element_per_word() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[30, 20, 10]);
    for (element, insert) in [(7, true), (8, true), (7, false), (10, false), (20, false)] {
        assert!(stage(&mut journal, set, element, insert));
    }

    // Each log's index 0 is its byte length; elements follow one per word.
    let id = KeyCodec::derive_key(set.into());
    let read = |journal: &mut Journal<EmptyDB>, property, index| {
        let key = KeyCodec::delta(property, id).key(index).unwrap();
        with_internals(journal, |internals| internals.read(OWNER, key).unwrap())
    };
    let added = (0..3)
        .map(|i| read(&mut journal, Property::DeltaAdded, i))
        .collect::<Vec<_>>();
    assert_eq!(added, [U256::from(64), U256::ZERO, U256::from(8)]); // 7 cancelled: zero word.
    let cancelled = (0..2)
        .map(|i| read(&mut journal, Property::DeltaCancelled, i))
        .collect::<Vec<_>>();
    assert_eq!(cancelled, [U256::from(32), U256::from(0b1)]); // Position 0 is cancelled.
    let removals = (0..3)
        .map(|i| read(&mut journal, Property::PendingRemovals, i))
        .collect::<Vec<_>>();
    assert_eq!(removals, [U256::from(64), U256::from(20), U256::from(10)]); // By index position.
}

#[test]
fn at_skips_pending_removals_and_cancelled_additions() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[1, 2, 3, 4, 5, 6]);
    exist(&mut journal);
    for (element, insert) in [
        (5, false),
        (2, false),
        (9, true),
        (7, true),
        (9, false),
        (3, false),
        (8, true),
    ] {
        assert!(stage(&mut journal, set, element, insert));
    }
    // 2, 3 and 5 are pending removal; 9 is cancelled.
    assert_eq!(elements(&mut journal, set), vec![1, 4, 6, 7, 8]);
    assert_eq!(length(&mut journal, set), U256::from(5));
}

/// Returns a journal seeded with `set` committed as `elements`, standing in for one sequence.
fn sequence(set: B256, elements: &[u64]) -> Journal<EmptyDB> {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    commit(&mut journal, set, elements);
    exist(&mut journal);
    journal
}

/// Marks OWNER as an existing account, as a Set owner is a contract.
fn exist(journal: &mut Journal<EmptyDB>) {
    let account = journal.inner.state.get_mut(&OWNER).unwrap();
    account.status.remove(AccountStatus::LoadedAsNotExisting);
}

/// Copies OWNER's slots from `state` into a fresh journal, standing in for the next generation or
/// a load through the cache, which expands each Set.
fn reload(state: &EvmState) -> Journal<EmptyDB> {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    with_internals(&mut journal, |internals| {
        for (&key, slot) in &state[&OWNER].storage {
            internals.write(OWNER, key, slot.present_value).unwrap();
        }
        let sets: std::collections::BTreeSet<_> = state[&OWNER]
            .storage
            .keys()
            .filter_map(|&key| KeyCodec::decode(key))
            .map(|(set, ..)| set)
            .collect();
        for set in sets {
            Converter::expand(internals, OWNER, KeyCodec::length(set)).unwrap();
        }
    });
    // The slots are the base's, as a load through the fallback would read them.
    for slot in journal
        .inner
        .state
        .get_mut(&OWNER)
        .unwrap()
        .storage
        .values_mut()
    {
        slot.original_value = slot.present_value;
    }
    exist(&mut journal);
    journal
}

/// Returns `merged` as the store keeps it at block end: OWNER's pending deltas applied to its
/// committed Sets, kept as the list alone.
fn compact(merged: EvmState) -> EvmState {
    let mut delta = Delta::default();
    Applier::merge_delta_from(&mut delta, ID::default(), &merged[&OWNER].storage).unwrap();
    let list = Converter::compact(&mut StateDb::new(merged.clone()), OWNER, delta).unwrap();
    let mut persisted = merged;
    let storage = &mut persisted.get_mut(&OWNER).unwrap().storage;
    storage.retain(|&key, _| {
        KeyCodec::decode(key).is_some_and(|(_, property, ..)| {
            matches!(
                property,
                Property::Length | Property::Head | Property::Tail | Property::Node
            )
        })
    });
    storage.extend(list);
    persisted
}

/// Reads one of OWNER's slots from `db`.
fn slot(db: &mut StateDb, key: U256) -> U256 {
    db.read(OWNER, key).unwrap()
}

#[test]
fn sequences_merge_into_the_block_index_and_persist_as_the_committed_list() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let base = sequence(set, &[1, 2, 3]).inner.state;

    // Each sequence converts the same list and stages its own changes.
    let mut a = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut a, set, 2, false));
    assert!(stage(&mut a, set, 4, true));
    let mut b = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut b, set, 5, true));
    assert!(stage(&mut b, set, 6, true));
    assert!(stage(&mut b, set, 6, false));
    assert!(stage(&mut b, set, 1, false));

    let mut committer = EvmStateCommitter::with_target(base, EmptyDB::default());
    committer.buffer(
        ID {
            sequence: 1,
            ..ID::new(0, 1)
        },
        a.inner.state,
    );
    committer.buffer(
        ID {
            sequence: 2,
            ..ID::new(0, 2)
        },
        b.inner.state,
    );
    let merged = committer.commit().unwrap().into_inner();

    // The generation only merges the pending changes: the committed index stays as it was.
    let index = KeyCodec::delta(Property::Index, id);
    for (at, element) in [(0, 96), (1, 1), (2, 2), (3, 3)] {
        assert_eq!(
            merged[&OWNER].storage[&index.key(at).unwrap()].present_value,
            U256::from(element)
        );
    }
    let mut next = reload(&merged);
    assert_eq!(elements(&mut next, set), vec![3, 4, 5]);
    assert_eq!(length(&mut next, set), U256::from(3));
    assert!(!contains(&mut next, set, 1) && !contains(&mut next, set, 6));

    // A later generation re-inserts a committed element pending removal, which restores it.
    assert!(stage(&mut next, set, 2, true));
    let mut committer = EvmStateCommitter::with_target(merged, EmptyDB::default());
    committer.buffer(ID::new(0, 3), next.inner.state);

    // Block end applies the deltas to the committed list; the index never leaves the Set.
    let mut db = StateDb::new(compact(committer.commit().unwrap().into_inner()));
    let node = |element: u64| KeyCodec::element(Property::Node, id, U256::from(element));
    assert_eq!(slot(&mut db, KeyCodec::head(id)), U256::from(2));
    assert_eq!(slot(&mut db, KeyCodec::tail(id)), U256::from(5));
    assert_eq!(slot(&mut db, KeyCodec::length(id)), U256::from(4));
    for (element, successor) in [(2, 3), (3, 4), (4, 5), (5, 0), (1, 0)] {
        assert_eq!(slot(&mut db, node(element)), U256::from(successor));
    }
    assert_eq!(slot(&mut db, KeyCodec::indexed(id)), U256::ZERO);
    assert!(db.inner()[&OWNER].storage.iter().all(|(&key, value)| {
        value.present_value.is_zero()
            || KeyCodec::decode(key).is_some_and(|(_, property, ..)| {
                matches!(
                    property,
                    Property::Length | Property::Head | Property::Tail | Property::Node
                )
            })
    }));
    assert_eq!(elements(&mut reload(db.inner()), set), vec![2, 3, 4, 5]);
}

#[test]
fn persist_links_element_zero_as_an_empty_node() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let mut journal = sequence(set, &[7]);
    assert!(stage(&mut journal, set, 0, true));
    assert!(stage(&mut journal, set, 8, true));
    let mut committer =
        EvmStateCommitter::with_target(sequence(set, &[7]).inner.state, EmptyDB::default());
    committer.buffer(ID::new(0, 1), journal.inner.state);

    let mut db = StateDb::new(compact(committer.commit().unwrap().into_inner()));
    // 7 -> 0 leaves Node[7] empty; 0 -> 8 is a plain link.
    let node = |element: u64| KeyCodec::element(Property::Node, id, U256::from(element));
    assert_eq!(slot(&mut db, node(7)), U256::ZERO);
    assert_eq!(slot(&mut db, node(0)), U256::from(8));
    assert_eq!(slot(&mut db, KeyCodec::head(id)), U256::from(7));
    assert_eq!(slot(&mut db, KeyCodec::tail(id)), U256::from(8));
    assert_eq!(elements(&mut reload(db.inner()), set), vec![7, 0, 8]);
}

#[test]
fn merged_deltas_apply_like_the_sequences_in_turn() {
    let set = B256::repeat_byte(1);
    let base = sequence(set, &[1, 2, 3]).inner.state;
    let mut a = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut a, set, 2, false));
    assert!(stage(&mut a, set, 4, true));
    let mut b = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut b, set, 5, true));
    assert!(stage(&mut b, set, 6, true));
    assert!(stage(&mut b, set, 6, false));
    assert!(stage(&mut b, set, 1, false));
    let states = [
        (
            ID {
                sequence: 1,
                ..ID::new(0, 1)
            },
            &a.inner.state,
        ),
        (
            ID {
                sequence: 2,
                ..ID::new(0, 2)
            },
            &b.inner.state,
        ),
    ];

    // Applied one sequence at a time.
    let mut in_turn = StateDb::new(base.clone());
    for (id, state) in states {
        let mut delta = Delta::default();
        Applier::merge_delta_from(&mut delta, id, &state[&OWNER].storage).unwrap();
        Applier::apply(&mut in_turn, OWNER, delta).unwrap();
    }

    // Merged without a store, then applied once.
    let mut delta = Delta::default();
    for (id, state) in states {
        Applier::merge_delta_from(&mut delta, id, &state[&OWNER].storage).unwrap();
    }
    let mut once = StateDb::new(base);
    Applier::apply(&mut once, OWNER, delta).unwrap();

    // An absent slot reads as zero, so only non-zero values are compared.
    let values = |state: &EvmState| {
        state[&OWNER]
            .storage
            .iter()
            .filter(|(_, slot)| !slot.present_value.is_zero())
            .map(|(&key, slot)| (key, slot.present_value))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(values(once.inner()), values(in_turn.inner()));
    assert_eq!(elements(&mut reload(once.inner()), set), vec![3, 4, 5]);
}

#[test]
fn the_same_addition_from_two_states_is_indexed_once() {
    let set = B256::repeat_byte(1);
    let base = sequence(set, &[1, 2, 3]).inner.state;
    let mut a = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut a, set, 4, true));
    let mut b = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut b, set, 4, true));

    // Both states add 4; the lower ID's copy is kept and Length counts it once.
    let mut delta = Delta::default();
    Applier::merge_delta_from(
        &mut delta,
        ID {
            sequence: 2,
            ..ID::new(0, 2)
        },
        &b.inner.state[&OWNER].storage,
    )
    .unwrap();
    Applier::merge_delta_from(
        &mut delta,
        ID {
            sequence: 1,
            ..ID::new(0, 1)
        },
        &a.inner.state[&OWNER].storage,
    )
    .unwrap();
    let mut db = StateDb::new(base);
    Applier::apply(&mut db, OWNER, delta).unwrap();
    let mut next = reload(db.inner());
    assert_eq!(elements(&mut next, set), vec![1, 2, 3, 4]);
    assert_eq!(length(&mut next, set), U256::from(4));
}

#[test]
fn pending_changes_read_as_the_applied_set() {
    let set = B256::repeat_byte(4);
    let id = KeyCodec::derive_key(set.into());
    let mut journal = sequence(set, &[1, 2, 3, 4, 5, 6, 7, 8]);
    // Removals at the start and around the middle, a restored removal, a cancelled addition.
    for (element, insert) in [
        (4, false),
        (6, false),
        (1, false),
        (2, false),
        (2, true),
        (20, true),
        (22, true),
        (22, false),
        (21, true),
    ] {
        assert!(stage(&mut journal, set, element, insert));
    }
    let live = elements(&mut journal, set);
    assert_eq!(live, vec![2, 3, 5, 7, 8, 20, 21]);

    // The committed slots stay as they are; the pending changes are read over them.
    let pending = with_internals(&mut journal, |internals| {
        Pending::load(internals, OWNER, id).unwrap()
    });
    let mut read = |key| {
        with_internals(&mut journal, |internals| internals.read(OWNER, key))
            .map_err(|error| store::Error::Database(format!("{error:?}")))
    };
    let mut merged = |key| pending.read(key, &mut read).unwrap();
    let index = KeyCodec::delta(Property::Index, id);
    let position = |element: u64| KeyCodec::element(Property::Position, id, U256::from(element));
    assert_eq!(merged(KeyCodec::length(id)), U256::from(7));
    assert_eq!(merged(KeyCodec::indexed(id)), U256::from(1));
    assert_eq!(merged(index.key(0).unwrap()), U256::from(7 * 32));
    let order: Vec<u64> = (1..=8)
        .map(|at| merged(index.key(at).unwrap()).to::<u64>())
        .collect();
    assert_eq!(order, [2, 3, 5, 7, 8, 20, 21, 0]);
    for (rank, &element) in live.iter().enumerate() {
        assert_eq!(merged(position(element)), U256::from(rank + 1));
    }
    for element in [1, 4, 6, 22] {
        assert_eq!(merged(position(element)), U256::ZERO);
    }
}

#[test]
fn nested_layers_read_each_levels_changes_over_the_level_below() {
    let set = B256::repeat_byte(5);
    let id = KeyCodec::derive_key(set.into());
    // Level 1: committed 1..=6, 2 removed and 10 added, all pending.
    let mut journal = sequence(set, &[1, 2, 3, 4, 5, 6]);
    assert!(stage(&mut journal, set, 2, false));
    assert!(stage(&mut journal, set, 10, true));
    let outer = concurrent::Layer::<_, CrdtSlot, CacheKey, Loaded>::new(
        StateDb::new(journal.inner.state.clone()),
        1,
    );

    // Level 2 reads level 1 as committed: it removes 4 and level 1's 10, and adds 11.
    let mut child = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
        Some(outer),
    );
    for element in [4, 10] {
        assert!(Indexer::remove(&mut child, OWNER, id, U256::from(element)).unwrap());
    }
    assert!(Indexer::insert(&mut child, OWNER, id, U256::from(11)).unwrap());
    // Level 2's own pending changes hold only its own.
    let (added, removals): (Vec<U256>, Vec<U256>) = (
        KeyCodec::delta(Property::DeltaAdded, id)
            .decode(|key| child.read(OWNER, key))
            .unwrap(),
        KeyCodec::delta(Property::PendingRemovals, id)
            .decode(|key| child.read(OWNER, key))
            .unwrap(),
    );
    assert_eq!(added, [U256::from(11)]);
    assert_eq!(removals, [U256::from(4), U256::from(10)]);

    // Through level 2's layer, a reader sees committed + level 1 + level 2.
    let inner = concurrent::Layer::<_, CrdtSlot, CacheKey, Loaded>::new(child, 1);
    let mut reader = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
        Some(inner),
    );
    let live: Vec<u64> = (0..)
        .map_while(|at| Indexer::at(&mut reader, OWNER, id, U256::from(at)).unwrap())
        .map(|element| element.to::<u64>())
        .collect();
    assert_eq!(live, [1, 3, 5, 6, 11]);
    assert_eq!(
        Indexer::length(&mut reader, OWNER, id).unwrap(),
        U256::from(5)
    );
    for (element, position) in [
        (1, 1),
        (3, 2),
        (5, 3),
        (6, 4),
        (11, 5),
        (2, 0),
        (4, 0),
        (10, 0),
    ] {
        let key = KeyCodec::element(Property::Position, id, U256::from(element));
        assert_eq!(reader.read(OWNER, key).unwrap(), U256::from(position));
    }
}
