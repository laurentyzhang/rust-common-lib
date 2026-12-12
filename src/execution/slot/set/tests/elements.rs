use super::{Fields, IndexedElements};
use crate::collections::stable_index_map::StableIndexMap;
use crate::crdt::collections::IndexedSource;
use crate::execution::StateDb;
use alloy_primitives::{Address, U256};

const OWNER: Address = Address::repeat_byte(0x11);
const ID: [u8; 7] = [0, 1, 1, 1, 1, 1, 1];

/// Both maps holding `elements`, inserted in order; each insert must agree.
fn both(elements: &[u64]) -> (IndexedElements<StateDb>, StableIndexMap<U256>) {
    let mut two_way = IndexedElements::new(StateDb::default(), OWNER, ID, Fields::ENTRIES);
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
    two_way: &mut IndexedElements<StateDb>,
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
fn remove(two_way: &mut IndexedElements<StateDb>, stable: &mut StableIndexMap<U256>, element: u64) {
    let element = U256::from(element);
    assert_eq!(
        two_way.remove(element).unwrap(),
        stable.remove(&element).map(|(_, index)| index)
    );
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
    let check = |first: &IndexedElements<StateDb>,
                 second: &IndexedElements<StateDb>,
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

#[test]
fn a_reset_list_fills_again_without_its_old_elements() {
    let (mut two_way, _) = both(&[1, 0, 3, 4]);
    two_way.reset().unwrap();
    let mut stable = StableIndexMap::new(0);
    assert_same(&mut two_way, &mut stable, &[0, 1, 3, 4]);

    // Each new element takes a slot an old one left behind, 3 moving to the front.
    for added in [[3, 7], [8, 4]] {
        let added = added.map(U256::from);
        two_way.apply_delta(&[U256::from(1)], &added).unwrap();
        stable.apply_delta(&[U256::from(1)], &added);
        assert_same(&mut two_way, &mut stable, &[0, 1, 3, 4, 7, 8]);
    }
}
