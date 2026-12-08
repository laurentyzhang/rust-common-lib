//! Merges scalar slots: accepted states' PosDelta and NegDelta changes into the shared totals.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_evm::revm::state::EvmStorage;
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::{KeyCodec, Property};
use crate::execution::slot::DeltaMerger;
use crate::execution::workload::ID;
use crate::store::SlotStore;

/// Merges scalars by adding each state's delta changes; conflict detection keeps them in bounds.
pub struct Applier;

/// Pending scalar changes of one owner, collected from accepted states until they are applied.
#[derive(Debug, Default)]
pub struct Delta {
    /// Per slot: the summed change (present − original) for PosDelta and NegDelta, the new value
    /// for the other properties.
    pub(super) slots: HashMap<U256, U256>,
}

/// Returns whether a scalar slot property holds a delta magnitude.
fn is_delta(property: u8) -> bool {
    property == Property::PosDelta as u8 || property == Property::NegDelta as u8
}

impl DeltaMerger for Applier {
    type Delta = Delta;

    /// Adds the state's PosDelta and NegDelta changes; the other properties take the state's value
    /// where it changed them, as conflict detection lets only one state do so.
    fn merge_from(delta: &mut Delta, _id: ID, slots: &EvmStorage) -> Result<(), codec::Error> {
        for (&key, slot) in slots {
            let Some((_, _, property, _)) = KeyCodec::decode(key) else {
                continue;
            };
            if is_delta(property) {
                let total = delta.slots.entry(key).or_default();
                *total = total.wrapping_add(slot.present_value.wrapping_sub(slot.original_value));
            } else if slot.present_value != slot.original_value {
                delta.slots.insert(key, slot.present_value);
            }
        }
        Ok(())
    }

    /// Adds the summed PosDelta and NegDelta changes to the stored totals and writes the other
    /// changed properties.
    fn merge_into<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Delta,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug,
    {
        for (key, value) in delta.slots {
            let value = match KeyCodec::decode(key) {
                Some((_, _, property, _)) if is_delta(property) => store
                    .read(owner, key)
                    .map_err(store::Error::database)?
                    .wrapping_add(value),
                _ => value,
            };
            store
                .write(owner, key, value)
                .map_err(store::Error::database)?;
        }
        Ok(())
    }
}
