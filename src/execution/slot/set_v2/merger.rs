//! Merges Set slots: accepted states' calls, replayed into the shared state.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_evm::revm::state::EvmStorage;
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::property::{Cached, Pending, Persistent};
use super::{KeyCodec, Property, Set};
use crate::execution::slot::DeltaMerger;
use crate::execution::workload::ID;
use crate::store::SlotStore;

/// Merges Sets by replaying their calls; conflict detection leaves only independent calls over one
/// base.
pub struct Applier;

/// A Set call read from an accepted state: an appended element, or the removal or restore of the
/// element with a 16-byte ID, which is all its keys need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Insert(U256),
    Remove([u8; 16]),
    Restore([u8; 16]),
}

/// Set calls of one owner, collected from accepted states until they are replayed.
#[derive(Debug, Default)]
pub struct Delta {
    /// Per Set, in the order first changed: its ID and its calls, in (block, generation, sequence,
    /// job) order.
    pub(super) sets: Vec<([u8; 6], Vec<Call>)>,
}

/// Collects each owner's Set calls per Set, and replays them.
impl DeltaMerger for Applier {
    /// One owner's calls, one entry per Set.
    type Delta = Delta;

    /// Reads the state's own calls from the words it changed: its appends, the `Index` words past
    /// `Length`'s original value, in order; then its changed `Removed` marks, a set one a removal
    /// and a cleared one a restore. The committer merges the states in (block, generation,
    /// sequence, job) order, which the calls keep.
    fn merge_from(
        delta: &mut Self::Delta,
        _id: ID,
        slots: &EvmStorage,
    ) -> Result<(), codec::Error> {
        let position = |value: U256| u64::try_from(value).map_err(|_| codec::Error::Invalid);
        // Per Set: the appends, then the removal changes.
        let mut changes = HashMap::<[u8; 6], (Vec<Call>, Vec<Call>)>::default();
        for (&key, slot) in slots.iter().filter(|(_, slot)| slot.is_changed()) {
            match KeyCodec::decode(key) {
                Some((set, Property::Persistent(Persistent::Length), _)) => {
                    let index = KeyCodec::delta(Property::Cached(Cached::Index), set);
                    let appends = &mut changes.entry(set).or_default().0;
                    for at in position(slot.original_value)? + 1..=position(slot.present_value)? {
                        let element = slots
                            .get(&index.key(at)?)
                            .map_or(U256::ZERO, |slot| slot.present_value);
                        appends.push(Call::Insert(element));
                    }
                }
                Some((set, Property::Pending(Pending::Removed), id)) => {
                    changes
                        .entry(set)
                        .or_default()
                        .1
                        .push(if slot.present_value.is_zero() {
                            Call::Restore(id)
                        } else {
                            Call::Remove(id)
                        });
                }
                _ => {}
            }
        }
        for (set, (appends, removals)) in changes {
            let at = match delta.sets.iter().position(|(owned, _)| *owned == set) {
                Some(at) => at,
                None => {
                    delta.sets.push((set, Vec::new()));
                    delta.sets.len() - 1
                }
            };
            delta.sets[at].1.extend(appends.into_iter().chain(removals));
        }
        Ok(())
    }

    /// Replays the calls into `store` as `Set` calls: an insert of an element already there
    /// restores it if removed and is dropped otherwise, a removal of a missing or removed element
    /// is dropped. The committed elements keep their positions.
    fn merge_into<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Self::Delta,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug,
    {
        for (set, calls) in delta.sets {
            let mut target = Set::new(&mut *store, owner, set);
            for call in calls {
                match call {
                    Call::Insert(element) => target.insert(element)?,
                    Call::Remove(id) => target.remove_id(id)?,
                    Call::Restore(id) => target.restore(id)?,
                };
            }
        }
        Ok(())
    }
}
