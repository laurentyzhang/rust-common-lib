//! How the persistent store and the concurrency layers load their CRDT entries, and which slots
//! read through them.

use crate::store;
use std::cmp::Ordering;
use std::sync::Arc;

use alloy_primitives::{Address, U256};

use super::{FormatConverter, scalar, set};
use crate::crdt;
use crate::crdt::collections::SetDelta;
use crate::crdt::state::{CrdtDelta, DeltaOp};
use crate::execution::key::Key;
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

/// A CRDT's pending changes load themselves into a concurrency layer, which then reads its fallback
/// through them as if they were committed.
impl<DB: PhysicalStore<CacheKey, CacheVal>> Loadable<DB> for CrdtDelta {
    type Key = CacheKey;

    /// Loads `key`: a Set's pending changes, a scalar's net pending delta (`None` when its
    /// PosDelta and NegDelta cancel); nothing for any other key.
    fn load(fallback: &DB, key: &CacheKey) -> Result<Option<CrdtDelta>, store::Error> {
        // A slot of `owner`, read as a plain slot from the fallback; a missing one reads as zero.
        let read = |owner: Address, slot: U256| -> Result<U256, store::Error> {
            Ok(match fallback.get(&CacheKey::Slot(owner, slot))? {
                Some(CacheVal::Slot(slot)) => slot.present_value,
                _ => U256::ZERO,
            })
        };
        match *key {
            CacheKey::Set(owner, set) => {
                let pending = SetDelta::load(set, |slot| read(owner, slot))?;
                Ok(Some(CrdtDelta::U256Set(pending)))
            }
            CacheKey::Slot(owner, index) => {
                let pos = scalar::KeyCodec::with_property(index, scalar::Property::PosDelta as u8);
                let neg = scalar::KeyCodec::with_property(index, scalar::Property::NegDelta as u8);
                let (pos, neg) = (read(owner, pos)?, read(owner, neg)?);
                Ok(Some(match pos.cmp(&neg) {
                    Ordering::Greater => CrdtDelta::U256(DeltaOp::Add(pos - neg)),
                    Ordering::Less => CrdtDelta::U256(DeltaOp::Sub(neg - pos)),
                    Ordering::Equal => CrdtDelta::None,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Maps a Set's slot to the Set, and a scalar's slot to its Value; any other slot to none.
    fn key(address: Address, index: U256) -> Option<CacheKey> {
        match (
            scalar::KeyCodec::decode(index),
            set::KeyCodec::decode(index),
        ) {
            (Some(_), _) => Some(CacheKey::Slot(
                address,
                scalar::KeyCodec::with_property(index, scalar::Property::Value as u8),
            )),
            (_, Some((set, ..))) => Some(CacheKey::Set(address, set)),
            _ => None,
        }
    }

    /// Reads the slot as if the pending changes were committed: a pending slot as zero, a scalar's
    /// bounds as committed, anything else through the CRDT's own pending change.
    fn read(
        entry: &CrdtDelta,
        address: Address,
        index: U256,
        mut read: impl FnMut(U256) -> Result<U256, store::Error>,
    ) -> Result<U256, store::Error> {
        if crdt::KeyCodec::is_delta(&Key::Storage(address, index)) {
            return Ok(U256::ZERO);
        }
        if scalar::KeyCodec::decode(index)
            .is_some_and(|(_, _, property, _)| property != scalar::Property::Value as u8)
        {
            return read(index);
        }
        entry.read(index, read)
    }
}
