use super::{Set, SetDelta};
use crate::crdt::crdt::Crdt;
use crate::execution::set::KeyCodec;
use alloy_primitives::{U256, ruint::UintTryFrom};
use std::cmp::Ordering;
use std::hash::Hash;

/// Builds a delta from additions in order and removals.
fn delta<T: Clone + Eq + Hash + Ord>(added: &[T], removed: &[T]) -> SetDelta<T>
where
    U256: UintTryFrom<T>,
{
    let mut delta = SetDelta::default();
    for element in added {
        delta
            .added
            .insert(KeyCodec::id(U256::from(element.clone())), element.clone());
    }
    delta.removed = removed.iter().cloned().collect();
    delta
}

#[test]
fn default_is_empty() {
    let set = Set::<u64>::default();

    assert_eq!(set.value().unwrap().len(), 0);
    assert_eq!(set.delta.as_ref(), None);
}

#[test]
fn add_delta_does_not_change_value_until_applied() {
    let mut set = Set::default();
    let pending = delta(&[10, 20], &[]);

    set.add_delta(&pending).unwrap();

    assert_eq!(set.value().unwrap().get(&10), None);
    assert_eq!(set.delta.as_ref(), Some(&pending));
}

#[test]
fn apply_delta_adds_and_removes_entries() {
    let mut set = Set::default();
    set.add_delta(&delta(&[10, 20], &[])).unwrap();
    set.apply_delta().unwrap();

    set.add_delta(&delta(&[30], &[10])).unwrap();
    set.apply_delta().unwrap();

    let entries = set.value().unwrap();
    assert_eq!(entries.get(&10), None);
    assert_eq!(entries.get(&20), Some(&20));
    assert_eq!(entries.get(&30), Some(&30));
    assert_eq!(set.delta.as_ref(), None);
}

#[test]
fn add_delta_accumulates_unique_entries() {
    let mut set = Set::default();
    set.add_delta(&delta(&[10, 20], &[30])).unwrap();
    set.add_delta(&delta(&[20, 30], &[30, 40])).unwrap();

    // Additions keep first-insertion order; duplicates are merged.
    // Removing pending 30 stages it for removal and it keeps its slot; absent 30 and 40 are not
    // staged.
    let pending = set.delta.as_ref().unwrap();
    assert_eq!(pending.added.slots(), &[Some(10), Some(20), Some(30)]);
    assert_eq!(pending.removed, [30].into());

    set.apply_delta().unwrap();
    let entries = set.value().unwrap();
    assert_eq!(entries.get(&10), Some(&10));
    assert_eq!(entries.get(&20), Some(&20));
    assert_eq!(entries.get(&30), None);
    assert_eq!(entries.get(&40), None);
}

#[test]
fn delta_equality_depends_on_addition_order() {
    assert_eq!(delta(&[1, 2], &[3, 4]), delta(&[1, 2], &[4, 3]));
    assert_ne!(delta(&[1, 2], &[]), delta(&[2, 1], &[]));
}

#[test]
fn compare_uses_operation_count_and_places_none_last() {
    let mut one_operation = Set::default();
    one_operation.add_delta(&delta(&[1], &[])).unwrap();

    let mut two_operations = Set::default();
    two_operations.add_delta(&delta(&[1, 2], &[])).unwrap();

    let no_delta = Set::default();

    assert_eq!(one_operation.compare(&two_operations), Ordering::Less);
    assert_eq!(two_operations.compare(&one_operation), Ordering::Greater);
    assert_eq!(one_operation.compare(&one_operation), Ordering::Equal);
    assert_eq!(one_operation.compare(&no_delta), Ordering::Less);
    assert_eq!(no_delta.compare(&one_operation), Ordering::Greater);
    assert_eq!(no_delta.compare(&no_delta), Ordering::Equal);
}

/// Builds a set whose committed entries are `elements`, in order.
fn committed(elements: &[u64]) -> Set<u64> {
    let mut set = Set::default();
    set.add_delta(&delta(elements, &[])).unwrap();
    set.apply_delta().unwrap();
    set
}

#[test]
fn adding_committed_entry_only_cancels_its_pending_removal() {
    let mut set = committed(&[1]);

    // A no-op does not create a delta.
    assert!(!set.add_delta(&delta(&[1], &[])).unwrap());
    assert_eq!(set.delta.as_ref(), None);

    assert!(set.add_delta(&delta(&[], &[1])).unwrap());
    assert_eq!(set.delta.as_ref(), Some(&delta(&[], &[1])));

    assert!(set.add_delta(&delta(&[1], &[])).unwrap());
    assert_eq!(set.delta.as_ref(), Some(&SetDelta::default()));
}

#[test]
fn removing_pending_addition_leaves_hole_and_absent_removal_is_noop() {
    let mut set = Set::<u64>::default();

    assert!(set.add_delta(&delta(&[5], &[])).unwrap());
    assert!(!set.add_delta(&delta(&[5], &[])).unwrap());
    assert!(set.add_delta(&delta(&[], &[5])).unwrap());
    assert!(!set.add_delta(&delta(&[], &[6])).unwrap());

    // The removed addition keeps its slot, staged for removal, and reads as a hole.
    let pending = set.delta.as_ref().unwrap();
    assert_eq!(pending.added.slots(), &[Some(5)]);
    assert_eq!(pending.removed, [5].into());
    assert_eq!(set.get_at(0).unwrap(), None);

    // Re-adding it only cancels its removal, restoring it in its slot.
    assert!(set.add_delta(&delta(&[5], &[])).unwrap());
    let pending = set.delta.as_ref().unwrap();
    assert_eq!(pending.added.slots(), &[Some(5)]);
    assert!(pending.removed.is_empty());
    assert_eq!(set.get_at(0).unwrap(), Some(5));
}

#[test]
fn apply_delta_compacts_committed_entries() {
    let mut set = committed(&[1, 2, 3]);
    set.add_delta(&delta(&[4], &[2])).unwrap();
    set.apply_delta().unwrap();

    let entries = set.value().unwrap();
    assert_eq!(entries.span(), 3);
    assert_eq!(entries.get_at(0), Some(&1));
    assert_eq!(entries.get_at(1), Some(&3));
    assert_eq!(entries.get_at(2), Some(&4));
}

#[test]
fn get_at_reads_committed_then_pending_with_holes() {
    let mut set = committed(&[1, 2]);
    set.add_delta(&delta(&[3, 4], &[1])).unwrap();
    set.add_delta(&delta(&[], &[3])).unwrap();

    assert_eq!(set.span().unwrap(), 4);
    assert_eq!(set.len().unwrap(), 2);
    assert_eq!(set.get_at(0).unwrap(), None); // Pending removal.
    assert_eq!(set.get_at(1).unwrap(), Some(2));
    assert_eq!(set.get_at(2).unwrap(), None); // Cancelled addition.
    assert_eq!(set.get_at(3).unwrap(), Some(4));
    assert_eq!(set.get_at(4).unwrap(), None);

    assert!(!set.contains(&1).unwrap()); // Pending removal.
    assert!(set.contains(&2).unwrap());
    assert!(!set.contains(&3).unwrap()); // Cancelled addition.
    assert!(set.contains(&4).unwrap());
    assert!(!set.contains(&5).unwrap());
}

#[test]
fn equal_base_ignores_pending_changes() {
    let mut committed = Set::<u64>::default();
    committed.add_delta(&delta(&[1, 2], &[])).unwrap();
    committed.apply_delta().unwrap();
    let mut adding = committed.clone();
    adding.add_delta(&delta(&[3], &[])).unwrap();
    let mut removing = committed.clone();
    removing.add_delta(&delta(&[], &[1])).unwrap();

    assert!(adding.equal_base(&removing));
    assert!(adding.equal_base(&committed));
    // Full equality still sees the deltas.
    assert!(adding != removing);
}

#[test]
fn equal_base_compares_the_committed_entries() {
    let mut committed = Set::<u64>::default();
    committed.add_delta(&delta(&[1], &[])).unwrap();
    committed.apply_delta().unwrap();
    let mut pending = Set::<u64>::default();
    pending.add_delta(&delta(&[1], &[])).unwrap();

    // The same element, committed on one side and only pending on the other.
    assert!(!committed.equal_base(&pending));
    pending.apply_delta().unwrap();
    assert!(committed.equal_base(&pending));

    let mut other = Set::<u64>::default();
    other.add_delta(&delta(&[2], &[])).unwrap();
    other.apply_delta().unwrap();
    assert!(!committed.equal_base(&other));
}

#[test]
fn equal_base_holds_for_sets_emptied_by_removals() {
    let mut emptied = Set::<u64>::default();
    emptied.add_delta(&delta(&[1], &[])).unwrap();
    emptied.apply_delta().unwrap();
    emptied.add_delta(&delta(&[], &[1])).unwrap();
    emptied.apply_delta().unwrap();

    assert!(emptied.equal_base(&Set::default()));
}
