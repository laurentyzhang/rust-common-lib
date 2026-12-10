//! Merges Set slots: accepted states' changes, read from their pending maps, into the shared
//! pending maps.

use crate::common::codec;
use crate::store;
use std::cell::RefCell;
use std::fmt::Debug;
use std::marker::PhantomData;

use alloy_evm::revm::state::EvmStorage;
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::property::Pending;
use super::{KeyCodec, Layout, Property};
use crate::crdt::collections::SetDelta;
use crate::crdt::{Crdt, Set};
use crate::execution::slot::DeltaMerger;
use crate::execution::workload::ID;
use crate::store::SlotStore;

/// Merges Sets through the storage-backed Set's `add_delta`; conflict detection leaves only
/// independent changes over one base.
pub struct Applier;

/// One Set's changes, read from states' pending maps: the entries they added to each map, and the
/// slots of the base's pending removals they cancelled.
#[derive(Debug, Default)]
pub struct Changes {
    pub(super) added: Vec<U256>,             // New additions, in order.
    pub(super) removed: Vec<U256>,           // New removals.
    pub(super) cancelled_removals: Vec<u64>, // Slots in `REMOVED` of pending removals cancelled.
}

/// Pending Set changes of one owner, collected from accepted states until they are applied.
#[derive(Debug, Default)]
pub struct Delta {
    /// Per Set, in the order first changed: its ID and its changes.
    pub(super) sets: Vec<([u8; 6], Changes)>,
}

/// Reads each state's Set changes from its pending maps' original and present slots, and merges
/// them through the storage-backed Set.
impl DeltaMerger for Applier {
    /// One owner's pending changes, one entry per Set.
    type Delta = Delta;

    /// Keeps the state's own changes over its base: per pending map, the live entries past its
    /// original `Length` are new, and a `Removed` position going from set to empty cancels the
    /// base's removal at that slot; `ADDED` never loses an entry. The committer merges the states
    /// in (block, generation, sequence, job) order, which the additions keep.
    fn merge_from(
        delta: &mut Self::Delta,
        _id: ID,
        slots: &EvmStorage,
    ) -> Result<(), codec::Error> {
        let present = |key: U256| {
            slots
                .get(&key)
                .map_or(U256::ZERO, |slot| slot.present_value)
        };
        let index = |word: U256| u64::try_from(word).map_err(|_| codec::Error::Invalid);
        let mut changed = HashMap::<[u8; 6], Changes>::default();
        for (&key, slot) in slots {
            let Some((set, Property::Pending(property), _)) = KeyCodec::decode(key) else {
                continue;
            };
            let (before, after) = (slot.original_value, slot.present_value);
            let changes = changed.entry(set).or_default();
            match property {
                Pending::AddedLength | Pending::RemovedLength => {
                    let (layout, new) = if property == Pending::AddedLength {
                        (Layout::ADDED, &mut changes.added)
                    } else {
                        (Layout::REMOVED, &mut changes.removed)
                    };
                    for at in index(before)?..index(after)? {
                        let element = present(layout.index_key(set, at)?);
                        if present(layout.position_key(set, element)) == U256::from(at + 1) {
                            new.push(element);
                        }
                    }
                }
                Pending::Removed if !before.is_zero() && after.is_zero() => {
                    changes.cancelled_removals.push(index(before)? - 1);
                }
                _ => {}
            }
        }
        let empty = |changes: &Changes| {
            changes.added.is_empty()
                && changes.removed.is_empty()
                && changes.cancelled_removals.is_empty()
        };
        for (set, changes) in changed.into_iter().filter(|(_, changes)| !empty(changes)) {
            let at = match delta.sets.iter().position(|(owned, _)| *owned == set) {
                Some(at) => at,
                None => {
                    delta.sets.push((set, Changes::default()));
                    delta.sets.len() - 1
                }
            };
            let merged = &mut delta.sets[at].1;
            merged.added.extend(changes.added);
            merged.removed.extend(changes.removed);
            merged.cancelled_removals.extend(changes.cancelled_removals);
        }
        Ok(())
    }

    /// Writes the delta into the pending maps through the storage-backed Set's `add_delta`: a
    /// cancelled removal is an addition, which restores the element. An element both cancelled and
    /// removed again is left out, as the base already holds it so. The committed elements stay
    /// unchanged.
    fn merge_into<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug,
    {
        let store = RefCell::new(store);
        for (id, changes) in delta.sets {
            let mut set = Set::over(&store, owner, id);
            let Some(pending) = &set.delta else {
                continue;
            };
            let mut cancelled_removals = Vec::new();
            for at in changes.cancelled_removals {
                cancelled_removals.push(pending.removed.stored_at(at)?);
            }
            // Keeps the elements of `list` missing from `other`.
            let without = |list: &[U256], other: &[U256]| -> Vec<U256> {
                list.iter()
                    .filter(|element| !other.contains(element))
                    .copied()
                    .collect()
            };
            let mut added = changes.added;
            added.extend(without(&cancelled_removals, &changes.removed));
            let removed = without(&changes.removed, &cancelled_removals);
            set.add_delta(&SetDelta {
                added,
                removed,
                place_holder: PhantomData,
            })?;
        }
        Ok(())
    }
}
