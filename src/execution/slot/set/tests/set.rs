use super::layout::{self, Cached, Persistent};
use super::{
    Applier, Conflicts, Converter, Delta, Expansion, Fields, IndexedElements, KeyCodec, Layout, Set,
};
use crate::collections::stable_index_map::StableIndexMap;
use crate::crdt::collections::{IndexedSource, SetDelta};
use crate::crdt::{self, Crdt};
use crate::execution::{
    ApiAddress, CallInput, CallOutput, CallRouter, CallScheme, DeltaMerger, EvmStateCommitter,
    FormatConverter, ISet, Recorder, SetHandler, StateDb, Uuids,
};
use crate::execution::{JobResult, key::Key};
use crate::orchestrator::resolver::{Checker, ConflictDetector};
use crate::orchestrator::scheduler::ID;
use crate::store::SlotStore;
use alloy_evm::{
    EvmInternals,
    revm::{
        Journal,
        context::{BlockEnv, CfgEnv, JournalTr, TxEnv},
        context_interface::{
            cfg::GasParams,
            result::{ExecutionResult, Output, ResultAndState, ResultGas, SuccessReason},
        },
        database::EmptyDB,
        primitives::hardfork::SpecId,
        state::{AccountStatus, EvmState},
    },
};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};
use std::cell::RefCell;
use std::fmt::Debug;
use std::marker::PhantomData;

const OWNER: Address = Address::repeat_byte(0x11);
const SET_ID: [u8; 7] = [0, 1, 1, 1, 1, 1, 1];

/// Calls the Set handler as OWNER through the router.
fn invoke(journal: &mut Journal<EmptyDB>, call: &impl SolCall, scheme: CallScheme) -> CallOutput {
    record(journal, &call.abi_encode(), scheme, &mut Recorder::new(0))
}

/// Calls the Set handler as OWNER through the router with encoded `data`, its accesses going to
/// `recorder`.
fn record(
    journal: &mut Journal<EmptyDB>,
    data: &[u8],
    scheme: CallScheme,
    recorder: &mut Recorder,
) -> CallOutput {
    let (block, tx) = (BlockEnv::default(), TxEnv::default());
    let cfg: CfgEnv = CfgEnv::default();
    let input = CallInput {
        gas_params: &GasParams::default(),
        spec: SpecId::default(),
        in_join_phase: false,
        uuids: &Uuids::default(),
        caller: OWNER,
        target: ApiAddress::Set.address(),
        code_address: ApiAddress::Set.address(),
        value: U256::ZERO,
        input: data,
        gas_limit: 500_000,
        scheme,
    };
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::Set.address(), SetHandler)
        .unwrap();
    let mut internals = EvmInternals::new(journal, &block, &cfg, &tx);
    router
        .dispatch(&input, &mut internals, recorder)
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

/// Seeds `set` with committed `elements` as the cache delivers them: a linked list (Span, Head,
/// Tail and Node links), expanded.
fn commit(journal: &mut Journal<EmptyDB>, set: B256, elements: &[u64]) {
    let id = KeyCodec::derive_key(set.into());
    with_internals(journal, |internals| {
        let write = |internals: &mut EvmInternals<'_>, key, value| {
            internals.write(OWNER, key, value).unwrap()
        };
        write(internals, KeyCodec::span(id), U256::from(elements.len()));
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
                KeyCodec::element(
                    Layout::Persistent(Persistent::Node),
                    id,
                    U256::from(pair[0]),
                ),
                U256::from(pair[1]),
            );
        }
        let expanded =
            Converter::expand(KeyCodec::span(id), |key| internals.read(OWNER, key)).unwrap();
        for (key, slot) in expanded {
            internals.write(OWNER, key, slot.present_value).unwrap();
        }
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

/// Returns the slot count of `set` through the handler, removed elements' slots included.
fn length(journal: &mut Journal<EmptyDB>, set: B256) -> U256 {
    call::<U256>(journal, &ISet::lengthCall { set })
}

/// Reads `set`'s slots in order with `at` through the handler: the element, or `None` for a
/// removed one.
fn slots(journal: &mut Journal<EmptyDB>, set: B256) -> Vec<Option<u64>> {
    let decode = |output: CallOutput| <(bool, U256)>::abi_decode_params(&output.output).unwrap();
    (0..length(journal, set).to::<u64>())
        .map(|index| {
            let index = U256::from(index);
            let (live, element) = decode(invoke(
                journal,
                &ISet::atCall { set, index },
                CallScheme::StaticCall,
            ));
            live.then(|| element.to::<u64>())
        })
        .collect()
}

/// Reads `set`'s live elements in order with `at` through the handler.
fn elements(journal: &mut Journal<EmptyDB>, set: B256) -> Vec<u64> {
    slots(journal, set).into_iter().flatten().collect()
}

/// Reads `set`'s live pending additions and removals through OWNER's storage in `journal`.
fn pending(journal: &mut Journal<EmptyDB>, set: B256) -> (Vec<U256>, Vec<U256>) {
    let id = KeyCodec::derive_key(set.into());
    with_internals(journal, |internals| {
        let storage = RefCell::new(internals);
        let mut set = Set::new(&storage, OWNER, id);
        let delta = set.delta.as_mut().unwrap();
        (
            delta.added.elements().unwrap(),
            delta.removed.elements().unwrap(),
        )
    })
}

#[test]
fn key_layout_groups_slots_by_set() {
    let set = KeyCodec::derive_key(U256::from(1));
    let element = U256::from(7);
    let key =
        KeyCodec::element(Layout::Persistent(Persistent::Node), set, element).to_be_bytes::<32>();

    // [prefix:6][set ID:7, the conflicts byte first][layout:1][reserved:2][element hash:16].
    assert_eq!(&key[..4], b"ARCO");
    assert_eq!(set[0], Conflicts::Possible as u8);
    assert_eq!(&key[..13], &KeyCodec::prefix(set));
    assert_eq!(&key[6..13], &set);
    assert_eq!(key[13], Persistent::Node as u8);
    assert_eq!((key[14], key[15]), (0, 0));
    assert_eq!(&key[16..], &keccak256(element.to_be_bytes::<32>())[..16]);
    assert_eq!(
        KeyCodec::decode(U256::from_be_bytes(key)),
        Some((
            set,
            Layout::Persistent(Persistent::Node),
            key[16..].try_into().unwrap()
        ))
    );

    // Log keys carry the index in the 16-byte field.
    let log = KeyCodec::delta(Layout::Pending(layout::Pending::DeltaAdded), set)
        .key(3)
        .unwrap()
        .to_be_bytes::<32>();
    assert_eq!(&log[6..13], &set);
    assert_eq!(log[13], layout::Pending::DeltaAdded as u8);
    assert_eq!((log[14], log[15]), (0, 0));
    assert_eq!(&log[16..], &3u128.to_be_bytes());

    // A conflict-free Set with the same 6 bytes is a different Set.
    let mut free = set;
    free[0] = Conflicts::Free as u8;
    let free_key = KeyCodec::element(Layout::Persistent(Persistent::Node), free, element);
    assert_ne!(U256::from_be_bytes(key), free_key);
    assert_eq!(KeyCodec::decode(free_key).map(|(id, ..)| id), Some(free));

    // Undefined conflicts bytes and layouts and non-zero reserved bytes are rejected.
    let mut bad = key;
    bad[6] = 2;
    assert_eq!(KeyCodec::decode(U256::from_be_bytes(bad)), None);
    for layout in [13, 0x40] {
        let mut bad = key;
        bad[13] = layout;
        assert_eq!(KeyCodec::decode(U256::from_be_bytes(bad)), None);
    }
    for reserved in [14, 15] {
        let mut bad = key;
        bad[reserved] = 1;
        assert_eq!(KeyCodec::decode(U256::from_be_bytes(bad)), None);
    }
    assert_ne!(
        KeyCodec::span(set),
        KeyCodec::span(KeyCodec::derive_key(U256::from(2)))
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
fn removed_additions_keep_their_slots_and_are_restored_by_insert() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);

    assert!(stage(&mut journal, set, 7, true));
    assert!(!stage(&mut journal, set, 7, true)); // Already pending.
    assert!(stage(&mut journal, set, 8, true));
    assert!(stage(&mut journal, set, 7, false)); // Removed; keeps its slot.
    assert!(!stage(&mut journal, set, 7, false)); // Already removed: no-op.
    assert!(!contains(&mut journal, set, 7));
    assert_eq!(length(&mut journal, set), U256::from(2));
    assert_eq!(slots(&mut journal, set), [None, Some(8)]);

    // Re-adding restores it in its slot.
    assert!(stage(&mut journal, set, 7, true));
    assert_eq!(length(&mut journal, set), U256::from(2));
    assert_eq!(elements(&mut journal, set), [7, 8]);
    assert_eq!(
        pending(&mut journal, set),
        (vec![U256::from(7), U256::from(8)], vec![])
    );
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
    assert_eq!(length(&mut journal, set), U256::from(3));
    assert_eq!(slots(&mut journal, set), [None, Some(10), None]);

    // Pending additions follow the indexed elements.
    assert!(stage(&mut journal, set, 12, true));
    assert_eq!(slots(&mut journal, set), [None, Some(10), None, Some(12)]);

    // Re-inserting only cancels the pending removal.
    assert!(stage(&mut journal, set, 9, true));
    assert!(contains(&mut journal, set, 9));
    assert_eq!(length(&mut journal, set), U256::from(4));
    assert_eq!(elements(&mut journal, set), [9, 10, 12]);
    assert_eq!(
        pending(&mut journal, set),
        (vec![U256::from(12)], vec![U256::from(11)])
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

    // 0 can be removed and added like any other element; its removed slot isn't a stored 0.
    assert!(stage(&mut journal, set, 0, false));
    assert_eq!(slots(&mut journal, set), [Some(5), None, Some(6)]);
    assert!(stage(&mut journal, set, 0, true));
    assert_eq!(elements(&mut journal, set), [5, 0, 6]);
}

#[test]
fn pending_maps_keep_one_element_per_slot() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[30, 20, 10]);
    for (element, insert) in [(7, true), (8, true), (7, false), (10, false), (20, false)] {
        assert!(stage(&mut journal, set, element, insert));
    }

    // Each map's slots follow call order; a removed addition stays in `ADDED` and is staged in
    // `REMOVED` like a committed element.
    let id = KeyCodec::derive_key(set.into());
    with_internals(&mut journal, |internals| {
        let storage = RefCell::new(internals);
        let set = Set::new(&storage, OWNER, id);
        let delta = set.delta.as_ref().unwrap();
        assert_eq!(delta.added.span().unwrap(), 2);
        assert_eq!(delta.added.get_at(0).unwrap(), Some(U256::from(7)));
        assert_eq!(delta.added.get_at(1).unwrap(), Some(U256::from(8)));
        assert_eq!(delta.removed.span().unwrap(), 3);
        for (at, element) in [(0, 7), (1, 10), (2, 20)] {
            assert_eq!(delta.removed.get_at(at).unwrap(), Some(U256::from(element)));
        }
    });
}

#[test]
fn removed_elements_read_as_holes_in_their_slots() {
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
    // 2, 3 and 5 are removed, and so is the addition 9; each keeps its slot.
    assert_eq!(
        slots(&mut journal, set),
        [
            Some(1),
            None,
            None,
            Some(4),
            None,
            Some(6),
            None,
            Some(7),
            Some(8)
        ]
    );
    assert_eq!(length(&mut journal, set), U256::from(9));
    assert_eq!(
        call::<U256>(&mut journal, &ISet::countLiveCall { set }),
        U256::from(5)
    );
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
            let expanded =
                Converter::expand(KeyCodec::span(set), |key| internals.read(OWNER, key)).unwrap();
            for (key, slot) in expanded {
                internals.write(OWNER, key, slot.present_value).unwrap();
            }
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
    Applier::merge_from(&mut delta, ID::default(), &merged[&OWNER].storage).unwrap();
    let list = Converter::compact(&mut StateDb::new(merged.clone()), OWNER, delta).unwrap();
    let mut persisted = merged;
    let storage = &mut persisted.get_mut(&OWNER).unwrap().storage;
    storage.retain(|&key, _| {
        KeyCodec::decode(key).is_some_and(|(_, layout, ..)| {
            matches!(
                layout,
                Layout::Persistent(Persistent::Span)
                    | Layout::Persistent(Persistent::Head)
                    | Layout::Persistent(Persistent::Tail)
                    | Layout::Persistent(Persistent::Node)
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
    let index = KeyCodec::delta(Layout::Cached(Cached::Index), id);
    for (at, element) in [(0, 96), (1, 1), (2, 2), (3, 3)] {
        assert_eq!(
            merged[&OWNER].storage[&index.key(at).unwrap()].present_value,
            U256::from(element)
        );
    }
    let mut next = reload(&merged);
    assert_eq!(
        slots(&mut next, set),
        [None, None, Some(3), Some(4), Some(5), None]
    );
    assert_eq!(length(&mut next, set), U256::from(6));
    assert!(!contains(&mut next, set, 1) && !contains(&mut next, set, 6));

    // A later generation re-inserts a committed element pending removal, which restores it.
    assert!(stage(&mut next, set, 2, true));
    let mut committer = EvmStateCommitter::with_target(merged, EmptyDB::default());
    committer.buffer(ID::new(0, 3), next.inner.state);

    // Block end applies the deltas to the committed list; the index never leaves the Set.
    let mut db = StateDb::new(compact(committer.commit().unwrap().into_inner()));
    let node = |element: u64| {
        KeyCodec::element(
            Layout::Persistent(Persistent::Node),
            id,
            U256::from(element),
        )
    };
    assert_eq!(slot(&mut db, KeyCodec::head(id)), U256::from(2));
    assert_eq!(slot(&mut db, KeyCodec::tail(id)), U256::from(5));
    assert_eq!(slot(&mut db, KeyCodec::span(id)), U256::from(4));
    for (element, successor) in [(2, 3), (3, 4), (4, 5), (5, 0), (1, 0)] {
        assert_eq!(slot(&mut db, node(element)), U256::from(successor));
    }
    assert_eq!(slot(&mut db, KeyCodec::indexed(id)), U256::ZERO);
    assert!(db.inner()[&OWNER].storage.iter().all(|(&key, value)| {
        value.present_value.is_zero()
            || KeyCodec::decode(key).is_some_and(|(_, layout, ..)| {
                matches!(
                    layout,
                    Layout::Persistent(Persistent::Span)
                        | Layout::Persistent(Persistent::Head)
                        | Layout::Persistent(Persistent::Tail)
                        | Layout::Persistent(Persistent::Node)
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
    let node = |element: u64| {
        KeyCodec::element(
            Layout::Persistent(Persistent::Node),
            id,
            U256::from(element),
        )
    };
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
        Applier::merge_from(&mut delta, id, &state[&OWNER].storage).unwrap();
        Applier::merge_into(&mut in_turn, OWNER, delta).unwrap();
    }

    // Merged without a store, then applied once.
    let mut delta = Delta::default();
    for (id, state) in states {
        Applier::merge_from(&mut delta, id, &state[&OWNER].storage).unwrap();
    }
    let mut once = StateDb::new(base);
    Applier::merge_into(&mut once, OWNER, delta).unwrap();

    // The removals log's word order follows the hash order, so the Sets are compared, not the raw
    // slots: the same slots, holes included, and the same live count.
    let (mut once, mut in_turn) = (reload(once.inner()), reload(in_turn.inner()));
    assert_eq!(slots(&mut once, set), slots(&mut in_turn, set));
    let count =
        |journal: &mut Journal<EmptyDB>| call::<U256>(journal, &ISet::countLiveCall { set });
    assert_eq!(count(&mut once), count(&mut in_turn));
    assert_eq!(elements(&mut once, set), vec![3, 4, 5]);
}

/// Merges `state`'s Set changes into `db`.
fn merge(db: &mut StateDb, id: ID, state: &EvmState) {
    let mut delta = Delta::default();
    Applier::merge_from(&mut delta, id, &state[&OWNER].storage).unwrap();
    Applier::merge_into(db, OWNER, delta).unwrap();
}

#[test]
fn a_restore_cancels_an_earlier_states_removal() {
    let set = B256::repeat_byte(1);
    // The first state removes 2 and merges; the second, over the result, re-inserts it.
    let mut db = StateDb::new(sequence(set, &[1, 2, 3]).inner.state);
    let mut first = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut first, set, 2, false));
    merge(&mut db, ID::new(0, 1), &first.inner.state);
    let mut second = reload(db.inner());
    assert!(stage(&mut second, set, 2, true));
    merge(&mut db, ID::new(0, 2), &second.inner.state);

    let mut next = reload(db.inner());
    assert_eq!(pending(&mut next, set), (vec![], vec![]));
    assert_eq!(elements(&mut next, set), vec![1, 2, 3]);
}

#[test]
fn the_same_addition_from_two_states_is_indexed_once() {
    let set = B256::repeat_byte(1);
    let base = sequence(set, &[1, 2, 3]).inner.state;
    let mut a = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut a, set, 4, true));
    let mut b = sequence(set, &[1, 2, 3]);
    assert!(stage(&mut b, set, 4, true));

    // Both states add 4; it is kept once and takes one slot.
    let mut delta = Delta::default();
    Applier::merge_from(
        &mut delta,
        ID {
            sequence: 2,
            ..ID::new(0, 2)
        },
        &b.inner.state[&OWNER].storage,
    )
    .unwrap();
    Applier::merge_from(
        &mut delta,
        ID {
            sequence: 1,
            ..ID::new(0, 1)
        },
        &a.inner.state[&OWNER].storage,
    )
    .unwrap();
    let mut db = StateDb::new(base);
    Applier::merge_into(&mut db, OWNER, delta).unwrap();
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
    assert_eq!(elements(&mut journal, set), vec![2, 3, 5, 7, 8, 20, 21]);

    // The committed entries stay as they are; the pending maps are read over them, every element
    // keeping its slot.
    with_internals(&mut journal, |internals| {
        let storage = RefCell::new(internals);
        let mut set = Set::new(&storage, OWNER, id);
        assert_eq!(
            set.entries.elements().unwrap(),
            (1..=8).map(U256::from).collect::<Vec<_>>()
        );
        assert_eq!(set.length().unwrap(), 11);
        assert_eq!(set.count_live().unwrap(), 7);
    });
    assert_eq!(
        slots(&mut journal, set),
        [
            None,
            Some(2),
            Some(3),
            None,
            Some(5),
            None,
            Some(7),
            Some(8),
            Some(20),
            None,
            Some(21)
        ]
    );
}

#[test]
fn nested_layers_read_each_levels_changes_over_the_level_below() {
    let set = B256::repeat_byte(5);
    // Level 1: committed 1..=6, 2 removed and 10 added, all pending.
    let mut level = sequence(set, &[1, 2, 3, 4, 5, 6]);
    assert!(stage(&mut level, set, 2, false));
    assert!(stage(&mut level, set, 10, true));
    let level = level.inner.state;

    // Level 2 reads level 1's slots as stored: it removes 4 and level 1's 10, and adds 11.
    let mut child = reload(&level);
    for element in [4, 10] {
        assert!(stage(&mut child, set, element, false));
    }
    assert!(stage(&mut child, set, 11, true));
    assert_eq!(slots(&mut child, set), slots_after_both());
    assert_eq!(
        call::<U256>(&mut child, &ISet::countLiveCall { set }),
        U256::from(5)
    );

    // Its diff holds only its own changes: 11 added, 4 and level 1's 10 removed.
    let mut delta = Delta::default();
    Applier::merge_from(
        &mut delta,
        ID::default(),
        &child.inner.state[&OWNER].storage,
    )
    .unwrap();
    let [(_, changes)] = delta.sets.as_slice() else {
        panic!("one Set changed");
    };
    assert_eq!(changes.added, [U256::from(11)]);
    assert_eq!(changes.removed, [U256::from(4), U256::from(10)]);
    assert!(changes.cancelled_removals.is_empty());

    // Merged into level 1, a reader sees committed + level 1 + level 2.
    let mut db = StateDb::new(level);
    Applier::merge_into(&mut db, OWNER, delta).unwrap();
    let mut reader = reload(db.inner());
    assert_eq!(slots(&mut reader, set), slots_after_both());
    assert_eq!(elements(&mut reader, set), [1, 3, 5, 6, 11]);
    assert!(!contains(&mut reader, set, 10));

    // A further level re-adding level 1's 10 restores it in its slot once merged.
    assert!(stage(&mut reader, set, 10, true));
    merge(&mut db, ID::default(), &reader.inner.state);
    assert_eq!(elements(&mut reload(db.inner()), set), [1, 3, 5, 6, 10, 11]);
}

/// The slots of the nested layers' Set once both levels' changes are in.
fn slots_after_both() -> Vec<Option<u64>> {
    vec![
        Some(1),
        None,
        Some(3),
        None,
        Some(5),
        Some(6),
        None,
        Some(11),
    ]
}

/// A delta adding `added` in order and removing `removed`.
fn delta(added: &[u64], removed: &[u64]) -> SetDelta<U256> {
    let mut delta = SetDelta::default();
    for &element in added {
        let element = U256::from(element);
        delta.added.insert(KeyCodec::id(element), element);
    }
    delta.removed = removed.iter().map(|&element| U256::from(element)).collect();
    delta
}

#[test]
fn crdt_set_reads_the_same_over_either_map() {
    let mut two_way = IndexedElements::new(StateDb::default(), OWNER, SET_ID, Fields::ENTRIES);
    let mut stable = StableIndexMap::new(0);
    for element in [1, 2, 3, 4].map(U256::from) {
        two_way.insert(element).unwrap();
        stable.insert(element, element);
    }
    let pending = delta(&[5, 6], &[2]);
    let mut over_two_way = crdt::Set {
        entries: two_way,
        delta: Some(pending.clone()),
    };
    let mut over_stable = crdt::Set {
        entries: stable,
        delta: Some(pending),
    };

    assert_eq!(over_two_way.len().unwrap(), over_stable.len().unwrap());
    let span = over_stable.span().unwrap();
    assert_eq!(over_two_way.span().unwrap(), span);
    for index in 0..=span {
        assert_eq!(
            over_two_way.get_at(index).unwrap(),
            over_stable.get_at(index).unwrap()
        );
    }
    for element in [1, 2, 3, 5, 6, 7] {
        let element = U256::from(element);
        assert_eq!(
            over_two_way.contains(&element).unwrap(),
            over_stable.contains(&element).unwrap()
        );
    }
}

/// Asserts the storage-backed and in-memory sets read the same: counts, every slot and `probes`.
fn assert_same_view<S: SlotStore>(stored: &mut Set<S>, memory: &mut crdt::Set<U256>, probes: &[u64])
where
    S::Error: Debug,
{
    assert_eq!(stored.count_live().unwrap(), memory.len().unwrap());
    let span = memory.span().unwrap();
    assert_eq!(stored.length().unwrap(), span);
    for index in 0..=span {
        assert_eq!(stored.get_at(index).unwrap(), memory.get_at(index).unwrap());
    }
    for &probe in probes {
        let probe = U256::from(probe);
        assert_eq!(
            stored.contains(&probe).unwrap(),
            memory.contains(&probe).unwrap()
        );
    }
    assert_eq!(
        stored.entries.elements().unwrap(),
        IndexedSource::elements(&mut memory.entries).unwrap()
    );
}

#[test]
fn storage_backed_set_matches_the_in_memory_set() {
    // The set and its pending maps share one store; incoming deltas are element lists.
    let store = RefCell::new(StateDb::default());
    let mut stored = Set::new(&store, OWNER, SET_ID);
    let mut memory = crdt::Set::<U256>::default();
    let probes = [1, 2, 3, 4, 5, 6, 9];

    // Each round: added, removed, then whether to commit.
    let rounds: [(&[u64], &[u64], bool); 6] = [
        (&[1, 2, 3, 4], &[], true),
        (&[5, 2, 6], &[1, 5, 9], false),
        (&[5], &[], false), // Restores the removed addition 5 in its slot.
        (&[1], &[3], true),
        (&[], &[9], false),
        (&[9, 4], &[2, 6], true),
    ];
    for (added, removed, commit) in rounds {
        let incoming = SetDelta {
            added: added.iter().map(|&element| U256::from(element)).collect(),
            removed: removed.iter().map(|&element| U256::from(element)).collect(),
            place_holder: PhantomData,
        };
        assert_eq!(
            stored.add_delta(&incoming).unwrap(),
            memory.add_delta(&delta(added, removed)).unwrap()
        );
        assert_same_view(&mut stored, &mut memory, &probes);
        if commit {
            stored.apply_delta().unwrap();
            memory.apply_delta().unwrap();
            assert_same_view(&mut stored, &mut memory, &probes);
        }
    }
}

/// A call that changes a Set.
#[derive(Clone, Copy, Debug)]
enum Change {
    Insert(u64),
    Remove(u64),
    Prune,
}

/// Makes `change` to `set` through the handler; returns whether it changed anything.
fn change(journal: &mut Journal<EmptyDB>, set: B256, change: Change) -> bool {
    match change {
        Change::Insert(element) => stage(journal, set, element, true),
        Change::Remove(element) => stage(journal, set, element, false),
        Change::Prune => call::<bool>(journal, &ISet::pruneCall { set }),
    }
}

/// What a Set should hold, kept as plain lists.
#[derive(Default)]
struct Model {
    committed: Vec<u64>,
    added: Vec<u64>,
    removed: Vec<u64>,
}

impl Model {
    /// Makes `change`; returns whether it changed anything.
    fn change(&mut self, change: Change) -> bool {
        match change {
            Change::Insert(element) => {
                if let Some(at) = self.removed.iter().position(|&removed| removed == element) {
                    self.removed.remove(at);
                    return true;
                }
                let new = !self.live().contains(&element);
                if new {
                    self.added.push(element);
                }
                new
            }
            Change::Remove(element) => {
                let live = self.live().contains(&element);
                if live {
                    self.removed.push(element);
                }
                live
            }
            Change::Prune => {
                let pruned = !self.committed.is_empty();
                if pruned {
                    self.committed.clear();
                    self.removed.retain(|element| self.added.contains(element));
                }
                pruned
            }
        }
    }

    /// The elements by slot, `None` for a removed one.
    fn slots(&self) -> Vec<Option<u64>> {
        self.committed
            .iter()
            .chain(&self.added)
            .map(|element| (!self.removed.contains(element)).then_some(*element))
            .collect()
    }

    /// The live elements in order.
    fn live(&self) -> Vec<u64> {
        self.slots().into_iter().flatten().collect()
    }

    /// Ends the block: the live elements become the committed ones.
    fn commit(&mut self) {
        *self = Self {
            committed: self.live(),
            ..Default::default()
        };
    }
}

/// Asserts `set` reads as `model` through every call.
fn assert_reads(journal: &mut Journal<EmptyDB>, set: B256, model: &Model) {
    assert_eq!(slots(journal, set), model.slots());
    let live = model.live();
    assert_eq!(
        call::<U256>(journal, &ISet::countLiveCall { set }),
        U256::from(live.len())
    );
    for element in 0..8 {
        assert_eq!(contains(journal, set, element), live.contains(&element));
    }
}

/// Applies the block's changes in `block` to `base`, the state before it: through the list when
/// `listed`, as MDBX does, else through the index, as the cache does.
fn end_block(base: &EvmState, block: &EvmState, listed: bool) -> EvmState {
    let mut delta = Delta::default();
    Applier::merge_from(&mut delta, ID::default(), &block[&OWNER].storage).unwrap();
    let mut ended = base.clone();
    let storage = &mut ended.get_mut(&OWNER).unwrap().storage;
    let mut store = StateDb::new(base.clone());
    if listed {
        storage.retain(|&key, _| {
            KeyCodec::decode(key)
                .is_some_and(|(_, layout, _)| matches!(layout, Layout::Persistent(_)))
        });
        storage.extend(Converter::compact(&mut store, OWNER, delta).unwrap());
    } else {
        storage.extend(Converter::reindex(&mut store, OWNER, delta).unwrap());
    }
    ended
}

#[test]
fn prune_drops_the_committed_elements_and_keeps_the_blocks_additions() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[1, 2, 3]);
    for (element, insert) in [(2, false), (4, true), (5, true), (5, false)] {
        assert!(stage(&mut journal, set, element, insert));
    }

    let prune = ISet::pruneCall { set };
    assert!(
        invoke(&mut journal, &prune, CallScheme::StaticCall)
            .output
            .is_empty()
    );
    assert_eq!(length(&mut journal, set), U256::from(5));

    // The length restarts at the additions, the removed 5 keeping its slot.
    assert!(call::<bool>(&mut journal, &prune));
    assert_eq!(slots(&mut journal, set), [Some(4), None]);
    assert_eq!(
        call::<U256>(&mut journal, &ISet::countLiveCall { set }),
        U256::from(1)
    );
    assert!([1, 2, 3, 5].map(|element| contains(&mut journal, set, element)) == [false; 4]);
    assert!(!stage(&mut journal, set, 1, false)); // Nothing left to remove.
    assert!(!call::<bool>(&mut journal, &prune)); // Nor to prune.

    // Dropped elements come back as new ones, whether removed before the prune or not; an
    // addition is still restored in its slot.
    for element in [3, 2, 5] {
        assert!(stage(&mut journal, set, element, true));
    }
    assert_eq!(elements(&mut journal, set), [4, 5, 3, 2]);
}

#[test]
fn prune_reads_merges_and_commits_like_a_plain_list() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let mut seed = 7u64;
    let mut random = |below: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % below
    };
    let mut prunes = 0;
    for _ in 0..8 {
        let mut model = Model {
            committed: vec![1, 0, 3, 5],
            ..Default::default()
        };
        let mut base = reload(&sequence(set, &[1, 0, 3, 5]).inner.state)
            .inner
            .state;
        // One journal takes every change itself, applying the pending ones at each block's end.
        let mut direct = reload(&base);
        for _ in 0..3 {
            // The block's levels: each runs over the ones merged before it.
            let mut block = StateDb::new(base.clone());
            for _ in 0..4 {
                let mut level = reload(block.inner());
                for _ in 0..random(4) {
                    let next = match random(9) {
                        0 => Change::Prune,
                        1..=4 => Change::Insert(random(8)),
                        _ => Change::Remove(random(8)),
                    };
                    let changed = model.change(next);
                    prunes += usize::from(changed && matches!(next, Change::Prune));
                    assert_eq!(change(&mut level, set, next), changed);
                    assert_eq!(change(&mut direct, set, next), changed);
                }
                assert_reads(&mut level, set, &model);
                merge(&mut block, ID::default(), &level.inner.state);
                assert_reads(&mut reload(block.inner()), set, &model);
            }
            assert_reads(&mut direct, set, &model);

            // Block end: the list and the index hold the live elements, with no holes.
            model.commit();
            with_internals(&mut direct, |internals| {
                let storage = RefCell::new(internals);
                Set::new(&storage, OWNER, id).apply_delta().unwrap();
            });
            assert_reads(&mut direct, set, &model);
            let [list, index] = [true, false].map(|listed| end_block(&base, block.inner(), listed));
            assert_reads(&mut reload(&list), set, &model);
            assert_reads(&mut reload(&index), set, &model);
            base = reload(&list).inner.state;
        }
    }
    assert!(prunes >= 8, "{prunes}");
}

/// An earlier generation's state: 1, 2 and 3 committed, 4 and 5 added, 2 and 5 removed.
fn earlier_generation(set: B256) -> EvmState {
    let mut block = StateDb::new(reload(&sequence(set, &[1, 2, 3]).inner.state).inner.state);
    let mut earlier = reload(block.inner());
    for (element, insert) in [(4, true), (5, true), (2, false), (5, false)] {
        assert!(stage(&mut earlier, set, element, insert));
    }
    merge(&mut block, ID::default(), &earlier.inner.state);
    block.into_inner()
}

#[test]
fn a_prune_merges_with_parallel_changes_in_any_order() {
    let set = B256::repeat_byte(1);
    let base = earlier_generation(set);
    let cases: [(&[Change], &[Change], &[Option<u64>]); 7] = [
        // Both prune, and both add 1 back: one new element.
        (
            &[Change::Prune, Change::Insert(1)],
            &[Change::Prune, Change::Insert(1)],
            &[Some(4), None, Some(1)],
        ),
        (
            &[Change::Prune],
            &[Change::Insert(6)],
            &[Some(4), None, Some(6)],
        ),
        // Removing a committed element leaves no removal behind.
        (&[Change::Prune], &[Change::Remove(1)], &[Some(4), None]),
        (&[Change::Prune], &[Change::Remove(4)], &[None, None]),
        // The prune drops a committed element restored beside it, but not a restored addition.
        (&[Change::Prune], &[Change::Insert(2)], &[Some(4), None]),
        (&[Change::Prune], &[Change::Insert(5)], &[Some(4), Some(5)]),
        // 2, pending removal when pruned, comes back as a new element and is removed again.
        (
            &[Change::Prune, Change::Insert(2), Change::Remove(2)],
            &[],
            &[Some(4), None, None],
        ),
    ];
    for (first, second, expected) in cases {
        let states = [first, second].map(|changes| {
            let mut journal = reload(&base);
            for &next in changes {
                assert!(change(&mut journal, set, next), "{next:?}");
            }
            journal.inner.state
        });
        for order in [[0, 1], [1, 0]] {
            let mut delta = Delta::default();
            for at in order {
                let storage = &states[at][&OWNER].storage;
                Applier::merge_from(&mut delta, ID::default(), storage).unwrap();
            }
            let mut db = StateDb::new(base.clone());
            Applier::merge_into(&mut db, OWNER, delta).unwrap();
            let mut merged = reload(db.inner());
            assert_eq!(slots(&mut merged, set), expected, "{first:?} | {second:?}");
            assert_eq!(
                call::<U256>(&mut merged, &ISet::countLiveCall { set }),
                U256::from(expected.iter().flatten().count())
            );
        }
    }
}

/// Runs the encoded `calls` over `base` as one transaction, and returns its result as the detector
/// takes it.
fn transaction(base: &EvmState, calls: &[Vec<u8>]) -> JobResult<()> {
    let mut journal = reload(base);
    let mut recorder = Recorder::new(0);
    for data in calls {
        record(&mut journal, data, CallScheme::Call, &mut recorder);
    }
    JobResult::new(
        ID::default(),
        Ok(ResultAndState::new(
            ExecutionResult::Success {
                reason: SuccessReason::Stop,
                gas: ResultGas::default(),
                logs: Vec::new(),
                output: Output::Call(Bytes::new()),
            },
            journal.inner.state,
        )),
        None,
        recorder.drain(),
    )
}

/// Returns whether the detector finds a conflict between `first` and `second`, run over `base` in
/// parallel.
fn conflicts(base: &EvmState, first: &[Vec<u8>], second: &[Vec<u8>]) -> bool {
    let mut detector = ConflictDetector::new(vec![Box::new(Expansion::new())]);
    let records = [(1, first), (2, second)].map(|(sequence, calls)| {
        transaction(base, calls).to_records(ID {
            sequence,
            ..ID::new(0, sequence)
        })
    });
    detector.import(records.into_iter().flatten().collect());
    let verdicts = detector.check();
    assert_eq!(verdicts.len(), 2);
    verdicts.iter().any(|verdict| !verdict.conflicts.is_empty())
}

#[test]
fn a_prune_conflicts_only_with_reads_of_what_it_changes() {
    let set = B256::repeat_byte(1);
    let base = earlier_generation(set);
    let insert = |element: u64| {
        let element = U256::from(element);
        ISet::insertCall { set, element }.abi_encode()
    };
    let remove = |element: u64| {
        let element = U256::from(element);
        ISet::removeCall { set, element }.abi_encode()
    };
    let contains = |element: u64| {
        let element = U256::from(element);
        ISet::containsCall { set, element }.abi_encode()
    };
    let at = |index: u64| {
        let index = U256::from(index);
        ISet::atCall { set, index }.abi_encode()
    };
    let prune = ISet::pruneCall { set }.abi_encode();
    let length = ISet::lengthCall { set }.abi_encode();
    let count_live = ISet::countLiveCall { set }.abi_encode();
    let other = B256::repeat_byte(2);
    let cases = [
        ("prune", vec![prune.clone()], false),
        ("prune and insert", vec![prune.clone(), insert(1)], false),
        ("insert a new element", vec![insert(6)], false),
        ("insert a committed element", vec![insert(1)], false),
        ("restore a committed element", vec![insert(2)], false),
        ("restore an addition", vec![insert(5)], false),
        ("remove a committed element", vec![remove(1)], false),
        ("remove an addition", vec![remove(4)], false),
        ("contains a committed element", vec![contains(1)], true),
        // The prune clears 2's pending removal, which the call reads in case 2 is restored.
        ("contains a removed element", vec![contains(2)], true),
        (
            "contains an element it removed itself",
            vec![remove(1), contains(1)],
            false,
        ),
        ("contains an addition", vec![contains(4)], false),
        ("contains an absent element", vec![contains(9)], false),
        ("at", vec![at(0)], true),
        ("length", vec![length.clone()], true),
        ("countLive", vec![count_live], true),
        (
            "another set",
            vec![ISet::lengthCall { set: other }.abi_encode()],
            false,
        ),
    ];
    for (name, calls, expected) in cases {
        let prune = [prune.clone(), insert(7)];
        assert_eq!(conflicts(&base, &prune, &calls), expected, "{name}");
        assert_eq!(conflicts(&base, &calls, &prune), expected, "{name}");
    }

    // Once the block pruned the set, a later prune changes nothing and conflicts with nothing.
    let mut block = StateDb::new(base);
    let mut earlier = reload(block.inner());
    assert!(change(&mut earlier, set, Change::Prune));
    merge(&mut block, ID::default(), &earlier.inner.state);
    let base = block.into_inner();
    for calls in [length, contains(1), contains(4), at(0)] {
        assert!(!conflicts(&base, std::slice::from_ref(&prune), &[calls]));
    }
}

#[test]
fn at_a_committed_index_conflicts_only_with_its_elements_removal_and_prune() {
    let set = B256::repeat_byte(1);
    let base = earlier_generation(set);
    let element = |element: u64| U256::from(element);
    let insert = |e: u64| {
        ISet::insertCall {
            set,
            element: element(e),
        }
        .abi_encode()
    };
    let remove = |e: u64| {
        ISet::removeCall {
            set,
            element: element(e),
        }
        .abi_encode()
    };
    let at = |index: u64| {
        let index = U256::from(index);
        ISet::atCall { set, index }.abi_encode()
    };
    let prune = ISet::pruneCall { set }.abi_encode();
    // Index 0 holds committed 1, index 3 the pending addition 4.
    let cases = [
        ("committed: insert", at(0), insert(6), false),
        ("committed: remove another element", at(0), remove(3), false),
        ("committed: remove its element", at(0), remove(1), true),
        ("committed: prune", at(0), prune, true),
        ("committed: at", at(0), at(0), false),
        ("pending: insert", at(3), insert(6), true),
        ("pending: remove", at(3), remove(1), false),
        ("pending: at", at(3), at(3), false),
    ];
    for (name, first, second, expected) in cases {
        let (first, second) = ([first], [second]);
        assert_eq!(conflicts(&base, &first, &second), expected, "{name}");
        assert_eq!(conflicts(&base, &second, &first), expected, "{name}");
    }
}

#[test]
fn a_remove_conflicts_only_with_reads_of_its_element_and_the_live_count() {
    let set = B256::repeat_byte(1);
    let base = earlier_generation(set);
    let element = |element: u64| U256::from(element);
    let insert = |e: u64| {
        ISet::insertCall {
            set,
            element: element(e),
        }
        .abi_encode()
    };
    let remove = |e: u64| {
        ISet::removeCall {
            set,
            element: element(e),
        }
        .abi_encode()
    };
    let contains = |e: u64| {
        ISet::containsCall {
            set,
            element: element(e),
        }
        .abi_encode()
    };
    let at = |index: u64| {
        let index = U256::from(index);
        ISet::atCall { set, index }.abi_encode()
    };
    // Removes committed 1, at index 0.
    let cases = [
        ("length", ISet::lengthCall { set }.abi_encode(), false),
        ("countLive", ISet::countLiveCall { set }.abi_encode(), true),
        ("at its index", at(0), true),
        ("at another committed index", at(2), false),
        ("at a pending index", at(3), false),
        ("contains its element", contains(1), true),
        ("contains another element", contains(3), false),
        ("insert", insert(6), false),
        ("remove another element", remove(3), false),
        ("remove the same element", remove(1), false),
        ("prune", ISet::pruneCall { set }.abi_encode(), false),
    ];
    for (name, calls, expected) in cases {
        let (first, second) = ([remove(1)], [calls]);
        assert_eq!(conflicts(&base, &first, &second), expected, "{name}");
        assert_eq!(conflicts(&base, &second, &first), expected, "{name}");
    }
}

#[test]
fn a_prune_records_one_removal_whatever_the_sets_size() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let elements: Vec<u64> = (1..=50).collect();
    let base = reload(&sequence(set, &elements).inner.state).inner.state;
    let changed: Vec<_> = transaction(&base, &[ISet::pruneCall { set }.abi_encode()])
        .to_records(ID::default())
        .into_iter()
        .filter(|record| record.data.operations != Default::default())
        .map(|record| {
            let operations = record.data.operations;
            let counts = [operations.removes, operations.reads, operations.writes];
            (record.key, counts.map(|counter| counter.count()))
        })
        .collect();
    assert_eq!(changed.len(), 3);
    assert!(changed.contains(&(Key::Storage(OWNER, KeyCodec::committed(id)), [1, 0, 0])));
    assert!(changed.contains(&(Key::Storage(OWNER, KeyCodec::span(id)), [0, 0, 0])));
    assert!(changed.contains(&(Key::Storage(OWNER, KeyCodec::members(id)), [0, 0, 0])));
}

/// The gas a call as OWNER uses and refunds.
fn gas(journal: &mut Journal<EmptyDB>, call: &impl SolCall) -> (u64, i64) {
    let output = invoke(journal, call, CallScheme::Call);
    (output.gas_used, output.gas_refunded)
}

#[test]
fn calls_cost_their_words_like_solidity_storage() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let set = B256::repeat_byte(1);
    commit(&mut journal, set, &[1, 2, 3]);
    journal.commit_tx(); // The committed elements are the transaction's starting values.
    let element = |element: u64| U256::from(element);
    let insert = |value| ISet::insertCall {
        set,
        element: element(value),
    };
    let remove = |value| ISet::removeCall {
        set,
        element: element(value),
    };
    let contains = |value| ISet::containsCall {
        set,
        element: element(value),
    };
    let at = ISet::atCall {
        set,
        index: U256::ZERO,
    };

    // A member's word goes 1 → 0 cold, then back to 1 warm, restoring it.
    assert_eq!(gas(&mut journal, &remove(2)), (5_000, 4_800));
    assert_eq!(gas(&mut journal, &insert(2)), (100, -2_000));
    // A new element's word goes 0 → 1 cold; again, it is unchanged and warm.
    assert_eq!(gas(&mut journal, &insert(4)), (22_100, 0));
    assert_eq!(gas(&mut journal, &insert(4)), (100, 0));
    assert_eq!(gas(&mut journal, &contains(4)), (100, 0));
    assert_eq!(gas(&mut journal, &contains(9)), (2_100, 0));
    // `length` and `countLive` read the one span word; each slot is a word of its own.
    assert_eq!(gas(&mut journal, &ISet::lengthCall { set }), (2_100, 0));
    assert_eq!(gas(&mut journal, &ISet::countLiveCall { set }), (100, 0));
    assert_eq!(gas(&mut journal, &at), (2_100, 0));
    assert_eq!(gas(&mut journal, &at), (100, 0));
    // A prune clears each committed element cold, without refunds.
    assert_eq!(gas(&mut journal, &ISet::pruneCall { set }), (15_000, 0));
    assert_eq!(gas(&mut journal, &ISet::pruneCall { set }), (0, 0));
}
