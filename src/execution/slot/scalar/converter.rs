//! Converts scalars at the persistent store: storage keeps only Min, Max and Value, so the pending
//! PosDelta and NegDelta fold into the Value.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_evm::revm::state::{EvmStorage, EvmStorageSlot};
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::{Delta, KeyCodec, Property};
use crate::execution::slot::FormatConverter;
use crate::store::SlotStore;

/// Converts a scalar between execution's format (five slots, its deltas pending) and storage's
/// (Min, Max and Value, its deltas folded in).
pub struct Converter;

/// Folds the pending deltas in at the persistent store; a scalar has nothing to expand.
impl FormatConverter for Converter {
    /// One owner's pending scalar changes.
    type Delta = Delta;

    /// Returns no slots: execution reads a scalar in the slots storage keeps.
    fn expand<E: From<codec::Error>>(
        _key: U256,
        _read: impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<HashMap<U256, EvmStorageSlot>, E> {
        Ok(HashMap::default())
    }

    /// Returns `owner`'s scalars once `delta` is folded in: each Value takes its PosDelta and
    /// NegDelta, the other changed properties stay as they are, and no delta is kept.
    fn compact<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Delta,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug,
    {
        let slot = |value: U256| EvmStorageSlot::new(value, Default::default());
        let mut folded = EvmStorage::default();
        // Each scalar's net delta, by its Value key.
        let mut net = HashMap::<U256, U256>::default();
        for (key, value) in delta.slots {
            let value_key = KeyCodec::with_property(key, Property::Value as u8);
            match KeyCodec::decode(key) {
                Some((_, _, property, _)) if property == Property::PosDelta as u8 => {
                    let total = net.entry(value_key).or_default();
                    *total = total.wrapping_add(value);
                }
                Some((_, _, property, _)) if property == Property::NegDelta as u8 => {
                    let total = net.entry(value_key).or_default();
                    *total = total.wrapping_sub(value);
                }
                _ => {
                    folded.insert(key, slot(value));
                }
            }
        }
        for (key, change) in net {
            let value = match folded.get(&key) {
                Some(changed) => changed.present_value,
                None => store.read(owner, key).map_err(store::Error::database)?,
            };
            folded.insert(key, slot(value.wrapping_add(change)));
        }
        Ok(folded)
    }

    /// Same as `compact`: a scalar has one stored format.
    fn reindex<S: SlotStore>(
        store: &mut S,
        owner: Address,
        delta: Delta,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug,
    {
        Self::compact(store, owner, delta)
    }
}
