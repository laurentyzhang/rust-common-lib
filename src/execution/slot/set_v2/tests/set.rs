use super::merger::Call;
use super::property::{Cached, Pending, Persistent};
use super::{Applier, Converter, Delta, KeyCodec, Property, Set};
use crate::crdt::state::CrdtDelta;
use crate::execution::evm::state::StateOverlay;
use crate::execution::{
    ApiAddress, CallInput, CallOutput, CallRouter, CallScheme, DeltaMerger, EvmStateCommitter,
    FormatConverter, ISet, Recorder, SetHandler, StateDb,
};
use crate::orchestrator::scheduler::ID;
use crate::store::SlotStore;
use crate::store::concurrent;
use alloy_evm::{
    EvmInternals,
    revm::{
        DatabaseCommit, Journal,
        context::{BlockEnv, CfgEnv, JournalTr, TxEnv},
        database::InMemoryDB,
        state::{AccountInfo, EvmState, EvmStorage},
    },
};
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};

const OWNER: Address = Address::repeat_byte(0x11);

/// Calls the Set handler as OWNER through the router.
fn invoke(
    journal: &mut Journal<InMemoryDB>,
    call: &impl SolCall,
    scheme: CallScheme,
) -> CallOutput {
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
    journal: &mut Journal<InMemoryDB>,
    call: &impl SolCall,
) -> T {
    T::abi_decode(&invoke(journal, call, CallScheme::Call).output).unwrap()
}

/// Runs `f` against OWNER's storage through a fresh `EvmInternals` over `journal`.
fn with_internals<R>(
    journal: &mut Journal<InMemoryDB>,
    f: impl FnOnce(&mut EvmInternals<'_>) -> R,
) -> R {
    let (block, tx) = (BlockEnv::default(), TxEnv::default());
    let cfg: CfgEnv = CfgEnv::default();
    f(&mut EvmInternals::new(journal, &block, &cfg, &tx))
}

/// Returns a store holding OWNER, an existing account, with `set` committed as `elements` the way
/// the cache delivers it: the list, expanded into the indexed format.
fn committed(set: B256, elements: &[u64]) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        OWNER,
        AccountInfo {
            nonce: 1,
            ..Default::default()
        },
    );
    let id = KeyCodec::derive_key(set.into());
    let state = run(&db, |journal| {
        with_internals(journal, |internals| {
            let (Some(&head), Some(&tail)) = (elements.first(), elements.last()) else {
                return;
            };
            let mut write =
                |key, value: u64| internals.write(OWNER, key, U256::from(value)).unwrap();
            write(KeyCodec::length(id), elements.len() as u64);
            write(KeyCodec::head(id), head);
            write(KeyCodec::tail(id), tail);
            for pair in elements.windows(2) {
                // A Node of 0 stays empty.
                write(node(id, pair[0]), pair[1]);
            }
            let expanded =
                Converter::expand(KeyCodec::length(id), |key| internals.read(OWNER, key)).unwrap();
            for (key, slot) in expanded {
                internals.write(OWNER, key, slot.present_value).unwrap();
            }
        })
    });
    db.commit(state);
    db
}

/// Runs `f` on a journal over `db`, standing in for one transaction, and returns its finished
/// state.
fn run(db: &InMemoryDB, f: impl FnOnce(&mut Journal<InMemoryDB>)) -> EvmState {
    let mut journal: Journal<InMemoryDB> = Journal::new(db.clone());
    f(&mut journal);
    journal.finalize()
}

/// Returns a journal over `db`, standing in for a reader of the next level.
fn reader(db: &InMemoryDB) -> Journal<InMemoryDB> {
    Journal::new(db.clone())
}

/// Merges `states` over `db` as a generation commit does, and returns `db` with the merge applied.
fn merge(db: &InMemoryDB, states: Vec<(ID, EvmState)>) -> (InMemoryDB, EvmState) {
    let mut committer = EvmStateCommitter::with_target(EvmState::default(), db.clone());
    for (id, state) in states {
        committer.buffer(id, state);
    }
    let merged = committer.commit().unwrap().into_inner();
    let mut next = db.clone();
    next.commit(merged.clone());
    (next, merged)
}

/// Returns a store over `db` that a merge writes into.
fn store(db: &InMemoryDB) -> StateDb<InMemoryDB> {
    StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
        Some(db.clone()),
    )
}

/// Returns `db` with `store`'s writes applied.
fn applied(db: &InMemoryDB, store: StateDb<InMemoryDB>) -> InMemoryDB {
    let mut next = db.clone();
    next.commit(store.into_inner());
    next
}

/// Returns the key of `element`'s Node in `set`.
fn node(set: [u8; 6], element: u64) -> U256 {
    KeyCodec::element(
        Property::Persistent(Persistent::Node),
        set,
        U256::from(element),
    )
}

/// Calls insert or remove on `set` and returns whether the Set changed.
fn stage(journal: &mut Journal<InMemoryDB>, set: B256, element: u64, insert: bool) -> bool {
    let element = U256::from(element);
    if insert {
        call::<bool>(journal, &ISet::insertCall { set, element })
    } else {
        call::<bool>(journal, &ISet::removeCall { set, element })
    }
}

/// Returns whether `set` contains `element` through the handler.
fn contains(journal: &mut Journal<InMemoryDB>, set: B256, element: u64) -> bool {
    call::<bool>(
        journal,
        &ISet::containsCall {
            set,
            element: U256::from(element),
        },
    )
}

/// Returns the span of `set` through the handler, removed elements' positions included.
fn length(journal: &mut Journal<InMemoryDB>, set: B256) -> U256 {
    call::<U256>(journal, &ISet::lengthCall { set })
}

/// Returns the live element count of `set` through the handler.
fn count_live(journal: &mut Journal<InMemoryDB>, set: B256) -> U256 {
    call::<U256>(journal, &ISet::countLiveCall { set })
}

/// Reads `set`'s positions in order with `at` through the handler: the element, or `None` for a
/// removed one.
fn slots(journal: &mut Journal<InMemoryDB>, set: B256) -> Vec<Option<u64>> {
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
fn elements(journal: &mut Journal<InMemoryDB>, set: B256) -> Vec<u64> {
    slots(journal, set).into_iter().flatten().collect()
}

/// Reads one of OWNER's words in `journal`.
fn word(journal: &mut Journal<InMemoryDB>, key: U256) -> u64 {
    with_internals(journal, |internals| internals.read(OWNER, key).unwrap()).to::<u64>()
}

#[test]
fn key_layout_groups_slots_by_set() {
    let set = KeyCodec::derive_key(U256::from(1));
    let element = U256::from(7);
    let key =
        KeyCodec::element(Property::Persistent(Persistent::Node), set, element).to_be_bytes::<32>();

    // [prefix:7][set ID:6][property:1][element hash:16][reserved:2].
    assert_eq!(&key[..4], b"ARCO");
    assert_eq!(&key[7..13], &set);
    assert_eq!(key[13], Persistent::Node as u8);
    assert_eq!(&key[14..30], &keccak256(element.to_be_bytes::<32>())[..16]);
    assert_eq!((key[30], key[31]), (0, 0));
    assert_eq!(
        KeyCodec::decode(U256::from_be_bytes(key)),
        Some((
            set,
            Property::Persistent(Persistent::Node),
            key[14..30].try_into().unwrap()
        ))
    );

    // Index keys carry the position in the 16-byte field.
    let index = KeyCodec::delta(Property::Cached(Cached::Index), set)
        .key(3)
        .unwrap()
        .to_be_bytes::<32>();
    assert_eq!(&index[7..13], &set);
    assert_eq!(index[13], Cached::Index as u8);
    assert_eq!(&index[14..30], &3u128.to_be_bytes());
    assert_eq!((index[30], index[31]), (0, 0));

    // Undefined properties, the old pending logs among them, and non-zero reserved bytes are
    // rejected.
    for property in [13, 0x20, 0x22, 0x23] {
        let mut bad = key;
        bad[13] = property;
        assert_eq!(KeyCodec::decode(U256::from_be_bytes(bad)), None);
    }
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
fn handler_stages_elements_per_set() {
    let (set, other) = (B256::repeat_byte(1), B256::repeat_byte(2));
    let mut journal = reader(&committed(set, &[]));
    let element = U256::from(7);

    let insert = ISet::insertCall { set, element };
    assert!(
        invoke(&mut journal, &insert, CallScheme::StaticCall)
            .output
            .is_empty()
    );
    assert!(call::<bool>(&mut journal, &insert));

    // The insert is visible in its own set only.
    assert!(contains(&mut journal, set, 7));
    assert!(!contains(&mut journal, other, 7));
    assert_eq!(length(&mut journal, set), U256::from(1));
    assert_eq!(length(&mut journal, other), U256::ZERO);
    assert_eq!(elements(&mut journal, set), [7]);
    assert!(elements(&mut journal, other).is_empty());
}

#[test]
fn removed_additions_keep_their_positions_and_are_restored_by_insert() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let mut journal = reader(&committed(set, &[]));

    assert!(stage(&mut journal, set, 7, true));
    assert!(!stage(&mut journal, set, 7, true)); // Already there.
    assert!(stage(&mut journal, set, 8, true));
    assert!(stage(&mut journal, set, 7, false)); // Removed; keeps its position.
    assert!(!stage(&mut journal, set, 7, false)); // Already removed: no-op.
    assert!(!contains(&mut journal, set, 7));
    assert_eq!(length(&mut journal, set), U256::from(2));
    assert_eq!(count_live(&mut journal, set), U256::from(1));
    assert_eq!(slots(&mut journal, set), [None, Some(8)]);

    // Re-adding restores it in its position.
    assert!(stage(&mut journal, set, 7, true));
    assert_eq!(length(&mut journal, set), U256::from(2));
    assert_eq!(elements(&mut journal, set), [7, 8]);
    let index = KeyCodec::delta(Property::Cached(Cached::Index), id);
    assert_eq!(word(&mut journal, index.key(1).unwrap()), 7);
    assert_eq!(word(&mut journal, index.key(2).unwrap()), 8);
    let removed = KeyCodec::element(Property::Pending(Pending::Removed), id, U256::from(7));
    assert_eq!(word(&mut journal, removed), 0);
    let holes = KeyCodec::encode(id, Property::Cached(Cached::Holes), [0; 16]);
    assert_eq!(word(&mut journal, holes), 0);
}

#[test]
fn committed_elements_are_removed_and_restored_in_place() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let mut journal = reader(&committed(set, &[9, 10, 11]));
    assert_eq!(elements(&mut journal, set), [9, 10, 11]);

    assert!(!stage(&mut journal, set, 9, true)); // Already committed.
    assert!(stage(&mut journal, set, 9, false));
    assert!(!stage(&mut journal, set, 9, false)); // Already removed.
    assert!(stage(&mut journal, set, 11, false));
    assert!(!contains(&mut journal, set, 9));
    assert_eq!(length(&mut journal, set), U256::from(3));
    assert_eq!(slots(&mut journal, set), [None, Some(10), None]);

    // Additions follow the committed elements.
    assert!(stage(&mut journal, set, 12, true));
    assert_eq!(slots(&mut journal, set), [None, Some(10), None, Some(12)]);

    // Re-inserting clears the removal mark; the element keeps its committed position.
    assert!(stage(&mut journal, set, 9, true));
    assert!(contains(&mut journal, set, 9));
    assert_eq!(length(&mut journal, set), U256::from(4));
    assert_eq!(elements(&mut journal, set), [9, 10, 12]);
    let removed = |element: u64| {
        KeyCodec::element(Property::Pending(Pending::Removed), id, U256::from(element))
    };
    assert_eq!(word(&mut journal, removed(9)), 0);
    assert_eq!(word(&mut journal, removed(11)), 1);
    assert_eq!(count_live(&mut journal, set), U256::from(3));
}

#[test]
fn element_zero_is_a_regular_member() {
    let set = B256::repeat_byte(1);
    let mut journal = reader(&committed(set, &[5, 0, 6]));

    // 5's Node is empty, read as 0 before Tail; absent elements still read as absent.
    assert!(contains(&mut journal, set, 5));
    assert!(contains(&mut journal, set, 0));
    assert!(!contains(&mut journal, set, 4));
    assert_eq!(elements(&mut journal, set), [5, 0, 6]);

    // 0 can be removed and added like any other element; its hole isn't a stored 0.
    assert!(stage(&mut journal, set, 0, false));
    assert_eq!(slots(&mut journal, set), [Some(5), None, Some(6)]);
    assert!(stage(&mut journal, set, 0, true));
    assert_eq!(elements(&mut journal, set), [5, 0, 6]);
}

#[test]
fn additions_extend_the_index_past_the_span() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let mut journal = reader(&committed(set, &[30, 20, 10]));
    for (element, insert) in [(7, true), (8, true), (7, false), (10, false), (20, false)] {
        assert!(stage(&mut journal, set, element, insert));
    }

    // One element per word, past the committed ones; each records its position + 1.
    let index = KeyCodec::delta(Property::Cached(Cached::Index), id);
    let entries: Vec<u64> = (1..=5)
        .map(|at| word(&mut journal, index.key(at).unwrap()))
        .collect();
    assert_eq!(entries, [30, 20, 10, 7, 8]);
    let position = |element: u64| {
        KeyCodec::element(Property::Cached(Cached::Position), id, U256::from(element))
    };
    assert_eq!(word(&mut journal, position(7)), 4);
    assert_eq!(word(&mut journal, position(8)), 5);
    assert_eq!(word(&mut journal, KeyCodec::length(id)), 5);
    let holes = KeyCodec::encode(id, Property::Cached(Cached::Holes), [0; 16]);
    assert_eq!(word(&mut journal, holes), 3);
    assert_eq!(
        slots(&mut journal, set),
        [Some(30), None, None, None, Some(8)]
    );
}

#[test]
fn removed_elements_read_as_holes_in_their_positions() {
    let set = B256::repeat_byte(1);
    let mut journal = reader(&committed(set, &[1, 2, 3, 4, 5, 6]));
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
    // 2, 3 and 5 are removed, and so is the addition 9; each keeps its position.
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
    assert_eq!(count_live(&mut journal, set), U256::from(5));
}

/// Applies the Set calls of `states`, each relative to the level below, to OWNER's committed
/// Sets in `db` as MDBX keeps them at block end; returns the list words written.
fn compact(db: &InMemoryDB, states: &[&EvmState]) -> EvmStorage {
    let mut delta = Delta::default();
    for state in states {
        Applier::merge_from(&mut delta, ID::default(), &state[&OWNER].storage).unwrap();
    }
    Converter::compact(&mut store(db), OWNER, delta).unwrap()
}

/// Walks OWNER's list of `set` in `db` with `list`'s words over it: `Head`, then each `Node`,
/// for `Length` elements.
fn walk(db: &InMemoryDB, list: &EvmStorage, set: [u8; 6]) -> Vec<u64> {
    with_internals(&mut reader(db), |internals| {
        let mut read = |key| {
            list.get(&key).map_or_else(
                || internals.read(OWNER, key).unwrap(),
                |slot| slot.present_value,
            )
        };
        let mut current = read(KeyCodec::head(set));
        let mut elements = Vec::new();
        for at in 0..read(KeyCodec::length(set)).to::<u64>() {
            if at > 0 {
                current = read(KeyCodec::element(
                    Property::Persistent(Persistent::Node),
                    set,
                    current,
                ));
            }
            elements.push(current.to::<u64>());
        }
        elements
    })
}

#[test]
fn sequences_merge_into_the_block_index_and_persist_as_the_committed_list() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let base = committed(set, &[1, 2, 3]);

    // Two sequences over the same base.
    let a = run(&base, |journal| {
        assert!(stage(journal, set, 2, false));
        assert!(stage(journal, set, 4, true));
    });
    let b = run(&base, |journal| {
        assert!(stage(journal, set, 5, true));
        assert!(stage(journal, set, 6, true));
        assert!(stage(journal, set, 6, false));
        assert!(stage(journal, set, 1, false));
    });
    let (first, first_merged) = merge(
        &base,
        vec![
            (
                ID {
                    sequence: 1,
                    ..ID::new(0, 1)
                },
                a,
            ),
            (
                ID {
                    sequence: 2,
                    ..ID::new(0, 2)
                },
                b,
            ),
        ],
    );

    // b's additions follow a's; every removed element keeps its position, b's 6 included.
    let mut next = reader(&first);
    assert_eq!(
        slots(&mut next, set),
        [None, None, Some(3), Some(4), Some(5), None]
    );
    assert_eq!(count_live(&mut next, set), U256::from(3));
    assert!(!contains(&mut next, set, 1) && !contains(&mut next, set, 6));

    // A later generation re-inserts a committed element removed earlier: restored in place.
    let c = run(&first, |journal| assert!(stage(journal, set, 2, true)));
    let (second, second_merged) = merge(&first, vec![(ID::new(0, 3), c)]);
    assert_eq!(
        slots(&mut reader(&second), set),
        [None, Some(2), Some(3), Some(4), Some(5), None]
    );

    // Block end applies the calls to the committed list; the index never leaves the Set.
    let list = compact(&base, &[&first_merged, &second_merged]);
    assert_eq!(walk(&base, &list, id), [2, 3, 4, 5]);
    assert_eq!(list[&KeyCodec::head(id)].present_value, U256::from(2));
    assert_eq!(list[&KeyCodec::tail(id)].present_value, U256::from(5));
    assert_eq!(list[&node(id, 1)].present_value, U256::ZERO);
    assert!(list.keys().all(|&key| {
        KeyCodec::decode(key).is_some_and(|(_, property, ..)| {
            matches!(
                property,
                Property::Persistent(Persistent::Length)
                    | Property::Persistent(Persistent::Head)
                    | Property::Persistent(Persistent::Tail)
                    | Property::Persistent(Persistent::Node)
            )
        })
    }));
}

#[test]
fn persist_links_element_zero_as_an_empty_node() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let base = committed(set, &[7]);
    let state = run(&base, |journal| {
        assert!(stage(journal, set, 0, true));
        assert!(stage(journal, set, 8, true));
    });
    let (_, merged) = merge(&base, vec![(ID::new(0, 1), state)]);

    let list = compact(&base, &[&merged]);
    // 7 -> 0 leaves Node[7] empty; 0 -> 8 is a plain link.
    assert_eq!(walk(&base, &list, id), [7, 0, 8]);
    assert!(!list.contains_key(&node(id, 7)));
    assert_eq!(list[&node(id, 0)].present_value, U256::from(8));
    assert_eq!(list[&KeyCodec::tail(id)].present_value, U256::from(8));
}

#[test]
fn merged_calls_apply_like_the_sequences_in_turn() {
    let set = B256::repeat_byte(1);
    let base = committed(set, &[1, 2, 3]);
    let a = run(&base, |journal| {
        assert!(stage(journal, set, 2, false));
        assert!(stage(journal, set, 4, true));
    });
    let b = run(&base, |journal| {
        assert!(stage(journal, set, 5, true));
        assert!(stage(journal, set, 6, true));
        assert!(stage(journal, set, 6, false));
        assert!(stage(journal, set, 1, false));
    });
    let states = [
        (
            ID {
                sequence: 1,
                ..ID::new(0, 1)
            },
            &a,
        ),
        (
            ID {
                sequence: 2,
                ..ID::new(0, 2)
            },
            &b,
        ),
    ];

    // Replayed one sequence at a time.
    let mut in_turn = store(&base);
    for (id, state) in states {
        let mut delta = Delta::default();
        Applier::merge_from(&mut delta, id, &state[&OWNER].storage).unwrap();
        Applier::merge_into(&mut in_turn, OWNER, delta).unwrap();
    }

    // Collected without a store, then replayed once.
    let mut delta = Delta::default();
    for (id, state) in states {
        Applier::merge_from(&mut delta, id, &state[&OWNER].storage).unwrap();
    }
    let mut once = store(&base);
    Applier::merge_into(&mut once, OWNER, delta).unwrap();

    let (mut once, mut in_turn) = (
        reader(&applied(&base, once)),
        reader(&applied(&base, in_turn)),
    );
    assert_eq!(slots(&mut once, set), slots(&mut in_turn, set));
    assert_eq!(count_live(&mut once, set), count_live(&mut in_turn, set));
    assert_eq!(elements(&mut once, set), vec![3, 4, 5]);
}

#[test]
fn a_restore_cancels_an_earlier_states_removal() {
    let set = B256::repeat_byte(1);
    let id = KeyCodec::derive_key(set.into());
    let base = committed(set, &[1, 2, 3]);
    // Block 1 removes 2; block 2, over block 1's state, re-inserts it.
    let first = run(&base, |journal| assert!(stage(journal, set, 2, false)));
    let mut over = base.clone();
    over.commit(first.clone());
    let second = run(&over, |journal| assert!(stage(journal, set, 2, true)));

    let mut delta = Delta::default();
    for (block, state) in [(1, &first), (2, &second)] {
        let at = ID {
            block,
            ..Default::default()
        };
        Applier::merge_from(&mut delta, at, &state[&OWNER].storage).unwrap();
    }
    let two = KeyCodec::id(U256::from(2));
    assert_eq!(
        delta.sets,
        [(id, vec![Call::Remove(two), Call::Restore(two)])]
    );
    let mut replayed = store(&base);
    Applier::merge_into(&mut replayed, OWNER, delta).unwrap();
    assert_eq!(
        elements(&mut reader(&applied(&base, replayed)), set),
        vec![1, 2, 3]
    );
}

#[test]
fn the_same_addition_from_two_states_is_indexed_once() {
    let set = B256::repeat_byte(1);
    let base = committed(set, &[1, 2, 3]);
    let a = run(&base, |journal| assert!(stage(journal, set, 4, true)));
    let b = run(&base, |journal| assert!(stage(journal, set, 4, true)));

    // Both states add 4; it is kept once and takes one position.
    let (merged, _) = merge(
        &base,
        vec![
            (
                ID {
                    sequence: 1,
                    ..ID::new(0, 1)
                },
                a,
            ),
            (
                ID {
                    sequence: 2,
                    ..ID::new(0, 2)
                },
                b,
            ),
        ],
    );
    let mut next = reader(&merged);
    assert_eq!(elements(&mut next, set), vec![1, 2, 3, 4]);
    assert_eq!(length(&mut next, set), U256::from(4));
}

#[test]
fn nested_layers_read_each_levels_words_as_they_are() {
    let set = B256::repeat_byte(5);
    let id = KeyCodec::derive_key(set.into());
    // Level 1: committed 1..=6, 2 removed and 10 added.
    let base = committed(set, &[1, 2, 3, 4, 5, 6]);
    let level = run(&base, |journal| {
        assert!(stage(journal, set, 2, false));
        assert!(stage(journal, set, 10, true));
    });
    let mut first = base.clone();
    first.commit(level);
    let outer = concurrent::LazyOverlay::<_, CrdtDelta>::new(store(&first), 1);

    // Level 2 reads level 1's words through its layer: it removes 4 and level 1's 10, and adds 11.
    let mut child = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
        Some(outer),
    );
    let mut level2 = Set::new(&mut child, OWNER, id);
    for element in [4, 10] {
        assert!(level2.remove(U256::from(element)).unwrap());
    }
    assert!(level2.insert(U256::from(11)).unwrap());
    assert_eq!(level2.count_live().unwrap(), U256::from(5));

    // Through level 2's layer, a reader sees committed + level 1 + level 2.
    let inner = concurrent::LazyOverlay::<_, CrdtDelta>::new(child, 1);
    let mut reader = StateDb::with_fallback(
        StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
        Some(inner),
    );
    let mut seen = Set::new(&mut reader, OWNER, id);
    let span = seen.length().unwrap();
    assert_eq!(span, U256::from(8));
    let live: Vec<u64> = (0..span.to::<u64>())
        .filter_map(|at| seen.at(U256::from(at)).unwrap())
        .map(|element| element.to::<u64>())
        .collect();
    assert_eq!(live, [1, 3, 5, 6, 11]);
    assert_eq!(seen.count_live().unwrap(), U256::from(5));
    // Removed elements keep their positions, marked `Removed`.
    for (element, position, removed) in [
        (1, 1, 0),
        (2, 2, 1),
        (4, 4, 1),
        (6, 6, 0),
        (10, 7, 1),
        (11, 8, 0),
    ] {
        let [position_key, removed_key] = [
            Property::Cached(Cached::Position),
            Property::Pending(Pending::Removed),
        ]
        .map(|property| KeyCodec::element(property, id, U256::from(element)));
        assert_eq!(
            reader.read(OWNER, position_key).unwrap(),
            U256::from(position)
        );
        assert_eq!(
            reader.read(OWNER, removed_key).unwrap(),
            U256::from(removed)
        );
    }
}
