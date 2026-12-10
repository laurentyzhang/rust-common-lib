//! How the persistent store loads its CRDT entries, and which slots read through them.

use crate::store;
use std::sync::Arc;

use alloy_primitives::{Address, U256};

use super::{FormatConverter, scalar, set};
use crate::store::PhysicalStore;
use crate::store::persistent::{CacheKey, CacheVal, Loadable};

/// Loads the persistent store's entries from MDBX's format: Sets are expanded from the store's
/// list into the indexed format, any other key read as is.
impl Loadable<Option<Arc<dyn PhysicalStore<CacheKey, CacheVal>>>> for CacheVal {
    type Key = CacheKey;

    /// Loads `key`, expanding a Set from its list.
    fn load(
        physical_store: &Option<Arc<dyn PhysicalStore<CacheKey, CacheVal>>>,
        key: &CacheKey,
    ) -> Result<Option<CacheVal>, store::Error> {
        let CacheKey::Set(owner, set) = *key else {
            return physical_store.get(key);
        };
        // The list's slots, read as plain slots from the store; a missing one reads as zero.
        let read = |key| -> Result<U256, store::Error> {
            Ok(match physical_store.get(&CacheKey::Slot(owner, key))? {
                Some(CacheVal::Slot(slot)) => slot.present_value,
                _ => U256::ZERO,
            })
        };
        let expanded = set::Converter::expand(set::KeyCodec::length(set), read)?;
        Ok(Some(CacheVal::Set(expanded)))
    }

    /// Maps a Set's slot to the whole Set and any other slot to itself, except a scalar's delta:
    /// the persistent store holds no deltas.
    fn key(address: Address, index: U256) -> Option<CacheKey> {
        if scalar::KeyCodec::is_delta(index) {
            return None;
        }
        Some(match set::KeyCodec::decode(index) {
            Some((set, ..)) => CacheKey::Set(address, set),
            None => CacheKey::Slot(address, index),
        })
    }

    /// Reads the slot from its entry: a Set's slot from the whole Set, as zero when the Set lacks
    /// it; a plain slot as it is.
    fn read(
        entry: &CacheVal,
        _address: Address,
        index: U256,
        mut read: impl FnMut(U256) -> Result<U256, store::Error>,
    ) -> Result<U256, store::Error> {
        match entry {
            CacheVal::Set(slots) => Ok(slots
                .get(&index)
                .map_or(U256::ZERO, |slot| slot.present_value)),
            CacheVal::Slot(slot) => Ok(slot.present_value),
            _ => read(index),
        }
    }
}
