//! Merges Set slots: accepted states' pending changes into the shared pending changes.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_evm::revm::state::EvmStorage;
use alloy_primitives::map::{HashMap, HashSet};
use alloy_primitives::{Address, U256};

use super::{KeyCodec, Property, Set, property};
use crate::crdt::collections::SetDelta;
use crate::execution::slot::DeltaMerger;
use crate::execution::workload::ID;
use crate::store::SlotStore;

/// Merges Sets by union; conflict detection leaves only independent deltas over one base.
pub struct Applier;

/// Pending Set changes of one owner, collected from accepted states until they are applied.
#[derive(Debug, Default)]
pub struct Delta {
    /// Per Set, in the order first changed: its ID and its pending changes.
    pub(super) sets: Vec<([u8; 6], SetDelta<U256>)>,
}

/// Collects each owner's Set changes per Set, and applies them as the calls that made them.
impl DeltaMerger for Applier {
    /// One owner's pending changes, one entry per Set.
    type Delta = Delta;

    /// Keeps the state's own changes over its base, read from the flags it changed: an `Added` flag
    /// set is an addition; a `Removed` flag set is a removal, and one cleared a restore, which
    /// cancels an earlier state's removal of the element, else is kept as an addition. An element
    /// the state both added and removed is left out. The committer merges the states in (block,
    /// generation, sequence, job) order, which the additions keep.
    fn merge_from(
        delta: &mut Self::Delta,
        _id: ID,
        slots: &EvmStorage,
    ) -> Result<(), codec::Error> {
        // A log word before and after the state.
        let word = |key: U256| {
            slots.get(&key).map_or((U256::ZERO, U256::ZERO), |slot| {
                (slot.original_value, slot.present_value)
            })
        };
        let position = |value: U256| u64::try_from(value).map_err(|_| codec::Error::Invalid);
        // Per Set: the additions by log position, restores first, then the removals.
        let mut changes = HashMap::<[u8; 6], (Vec<(u64, U256)>, Vec<U256>)>::default();
        for (&key, slot) in slots {
            let Some((set, Property::Pending(flag), _)) = KeyCodec::decode(key) else {
                continue;
            };
            let (before, after) = (slot.original_value, slot.present_value);
            let removals =
                || KeyCodec::delta(Property::Pending(property::Pending::PendingRemovals), set);
            match (flag, before.is_zero(), after.is_zero()) {
                (property::Pending::Added, true, false) => {
                    let log =
                        KeyCodec::delta(Property::Pending(property::Pending::DeltaAdded), set);
                    let at = position(after)?;
                    let element = word(log.key(at)?).1;
                    changes.entry(set).or_default().0.push((at, element));
                }
                (property::Pending::Removed, true, false) => {
                    let element = word(removals().key(position(after)?)?).1;
                    changes.entry(set).or_default().1.push(element);
                }
                (property::Pending::Removed, false, true) => {
                    let element = word(removals().key(position(before)?)?).0;
                    changes.entry(set).or_default().0.push((0, element));
                }
                _ => {}
            }
        }
        for (set, (mut added, removed)) in changes {
            added.sort_unstable_by_key(|&(at, _)| at);
            let both: HashSet<U256> = added
                .iter()
                .map(|&(_, element)| element)
                .filter(|element| removed.contains(element))
                .collect();
            let at = match delta.sets.iter().position(|(owned, _)| *owned == set) {
                Some(at) => at,
                None => {
                    delta.sets.push((set, SetDelta::default()));
                    delta.sets.len() - 1
                }
            };
            let pending = &mut delta.sets[at].1;
            for (logged_at, element) in added
                .into_iter()
                .filter(|(_, element)| !both.contains(element))
            {
                // A restore (logged at 0) of an element an earlier state removed cancels that removal.
                if logged_at == 0 && pending.removed.remove(&element) {
                    continue;
                }
                pending.added.insert(KeyCodec::id(element), element);
            }
            for element in removed
                .into_iter()
                .filter(|element| !both.contains(element))
            {
                pending.removed.insert(element);
            }
        }
        Ok(())
    }

    /// Writes the delta into the pending changes, which keep growing until the persistent store
    /// applies them, each change as the call that made it: the additions, then the removals. An
    /// addition restores a removed element in its slot and is dropped when present; a removal is
    /// dropped when absent or already removed. The committed elements stay unchanged.
    fn merge_into<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug,
    {
        for (set, pending) in delta.sets {
            for &element in pending.added.iter_live() {
                Set::insert(store, owner, set, element)?;
            }
            for &element in &pending.removed {
                Set::remove(store, owner, set, element)?;
            }
        }
        Ok(())
    }
}
