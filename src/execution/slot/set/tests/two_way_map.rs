use super::{Layout, TwoWayHashMap};
use crate::collections::stable_index_map::StableIndexMap;
use crate::crdt::Crdt;
use crate::crdt::collections::{IndexedSource, Set, SetDelta};
use crate::execution::StateDb;
use crate::execution::set::KeyCodec;
use crate::store::SlotStore;
use alloy_primitives::{Address, U256};
use std::cell::RefCell;
use std::fmt::Debug;
use std::marker::PhantomData;

const OWNER: Address = Address::repeat_byte(0x11);
const ID: [u8; 6] = [1; 6];

/// Both maps holding `elements`, inserted in order; each insert must agree.
fn both(elements: &[u64]) -> (TwoWayHashMap<StateDb>, StableIndexMap<U256>) {
    let mut two_way = TwoWayHashMap::new(StateDb::default(), OWNER, ID, Layout::ENTRIES);
    let mut stable = StableIndexMap::new(0);
    for &element in elements {
        let element = U256::from(element);
        assert_eq!(
            two_way.insert(element).unwrap(),
            stable.insert(element, element)
        );
    }
    (two_way, stable)
}

/// Asserts both maps read the same: count, elements, every slot past the end, and `probes`' positions.
fn assert_same(
    two_way: &mut TwoWayHashMap<StateDb>,
    stable: &mut StableIndexMap<U256>,
    probes: &[u64],
) {
    assert_eq!(two_way.len().unwrap(), IndexedSource::len(stable).unwrap());
    assert_eq!(
        two_way.elements().unwrap(),
        IndexedSource::elements(stable).unwrap()
    );
    for index in 0..=stable.span() {
        assert_eq!(
            two_way.at(index).unwrap(),
            IndexedSource::at(stable, index).unwrap()
        );
    }
    for &probe in probes {
        let probe = U256::from(probe);
        assert_eq!(
            two_way.position(&probe).unwrap(),
            IndexedSource::position(stable, &probe).unwrap()
        );
    }
}

/// Removes `element` from both maps; both must report the same index.
fn remove(two_way: &mut TwoWayHashMap<StateDb>, stable: &mut StableIndexMap<U256>, element: u64) {
    let element = U256::from(element);
    assert_eq!(
        two_way.remove(element).unwrap(),
        stable.remove(&element).map(|(_, index)| index)
    );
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
fn inserts_read_the_same() {
    let (mut two_way, mut stable) = both(&[3, 1, 0, 7]);
    // A duplicate is rejected by both.
    assert_eq!(two_way.insert(U256::from(1)).unwrap(), None);
    assert_eq!(stable.insert(U256::from(1), U256::from(1)), None);
    assert_same(&mut two_way, &mut stable, &[0, 1, 3, 7, 9]);
}

#[test]
fn removals_leave_the_same_holes() {
    let (mut two_way, mut stable) = both(&[1, 2, 3, 4, 5, 6]);
    for element in [2, 5, 9, 2] {
        remove(&mut two_way, &mut stable, element);
    }
    assert_same(&mut two_way, &mut stable, &[1, 2, 3, 4, 5, 6, 9]);
}

#[test]
fn reinserting_a_removed_element_appends_in_both() {
    let (mut two_way, mut stable) = both(&[1, 2, 3]);
    remove(&mut two_way, &mut stable, 2);
    let two = U256::from(2);
    assert_eq!(two_way.insert(two).unwrap(), Some(3));
    assert_eq!(stable.insert(two, two), Some(3));
    assert_same(&mut two_way, &mut stable, &[1, 2, 3]);
}

#[test]
fn compaction_closes_the_same_holes() {
    let (mut two_way, mut stable) = both(&[1, 2, 3, 4, 5, 6]);
    for element in [4, 1] {
        remove(&mut two_way, &mut stable, element);
    }
    two_way.compact().unwrap();
    stable.compact();
    assert_same(&mut two_way, &mut stable, &[1, 2, 3, 4, 5, 6]);

    // Inserts after compaction land at the same index; compacting without holes changes nothing.
    let nine = U256::from(9);
    assert_eq!(two_way.insert(nine).unwrap(), stable.insert(nine, nine));
    two_way.compact().unwrap();
    stable.compact();
    assert_same(&mut two_way, &mut stable, &[2, 3, 5, 6, 9]);
}

#[test]
fn crdt_set_reads_the_same_over_either_map() {
    let (two_way, stable) = both(&[1, 2, 3, 4]);
    let pending = delta(&[5, 6], &[2]);
    let mut over_two_way = Set {
        entries: two_way,
        delta: Some(pending.clone()),
    };
    let mut over_stable = Set {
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

#[test]
fn get_and_apply_delta_match() {
    let (mut two_way, mut stable) = both(&[1, 2, 3]);
    let removed = [U256::from(2), U256::from(8)];
    let added = [U256::from(4), U256::from(1)];
    two_way.apply_delta(&removed, &added).unwrap();
    stable.apply_delta(&removed, &added);
    assert_same(&mut two_way, &mut stable, &[1, 2, 3, 4, 8]);
    for element in [1, 2, 3, 4, 8] {
        let element = U256::from(element);
        assert_eq!(
            two_way.get(&element).unwrap(),
            stable.get(&element).copied()
        );
    }
}

#[test]
fn equality_matches() {
    let (mut first, mut stable_first) = both(&[1, 2, 3]);
    let (mut second, mut stable_second) = both(&[1, 2, 3]);
    let check = |first: &TwoWayHashMap<StateDb>,
                 second: &TwoWayHashMap<StateDb>,
                 stable_first: &StableIndexMap<U256>,
                 stable_second: &StableIndexMap<U256>| {
        assert_eq!(first == second, stable_first == stable_second);
    };
    check(&first, &second, &stable_first, &stable_second);
    assert!(first == second);

    remove(&mut first, &mut stable_first, 2);
    check(&first, &second, &stable_first, &stable_second);
    assert!(first != second);

    remove(&mut second, &mut stable_second, 2);
    check(&first, &second, &stable_first, &stable_second);

    // Compacting one side changes its layout.
    first.compact().unwrap();
    stable_first.compact();
    check(&first, &second, &stable_first, &stable_second);

    second.compact().unwrap();
    stable_second.compact();
    check(&first, &second, &stable_first, &stable_second);
    assert!(first == second);
}

/// Asserts the storage-backed and in-memory sets read the same: counts, every slot and `probes`.
fn assert_same_view<S: SlotStore>(
    stored: &mut Set<U256, TwoWayHashMap<S>, TwoWayHashMap<S>, TwoWayHashMap<S>>,
    memory: &mut Set<U256>,
    probes: &[u64],
) where
    S::Error: Debug,
{
    assert_eq!(stored.len().unwrap(), memory.len().unwrap());
    let span = memory.span().unwrap();
    assert_eq!(stored.span().unwrap(), span);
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
    let mut stored = Set::over(&store, OWNER, ID);
    let mut memory = Set::<U256>::default();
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
