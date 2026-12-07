//! How a concurrency layer loads each CRDT's pending changes, and which slots read through them.

use crate::store;
use std::cmp::Ordering;

use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::{scalar, set};
use crate::crdt;
use crate::crdt::collections::SetDelta;
use crate::crdt::state::{CrdtDelta, DeltaOp};
use crate::execution::key::Key;
use crate::store::persistent::{CacheKey, CacheVal, Expanding, Loadable};
use crate::store::{PhysicalStore, SlotStore};

/// A CRDT's pending changes load themselves into a concurrency layer, which then reads its fallback
/// through them as if they were committed.
impl<DB: PhysicalStore<CacheKey, CacheVal>> Loadable<DB> for CrdtDelta {
    type Key = CacheKey;

    /// Loads `key`: a Set's pending changes, a scalar's net pending delta (`None` when its
    /// PosDelta and NegDelta cancel); nothing for any other key.
    fn load(fallback: &DB, key: &CacheKey) -> Result<Option<CrdtDelta>, store::Error> {
        let mut reading = Expanding {
            physical_store: fallback,
            slots: HashMap::default(),
        };
        match *key {
            CacheKey::Set(owner, set) => {
                let pending = SetDelta::load(&mut reading, owner, set)?;
                Ok(Some(CrdtDelta::U256Set(pending)))
            }
            CacheKey::Slot(owner, index) => {
                let pos = scalar::KeyCodec::with_property(index, scalar::Property::PosDelta as u8);
                let neg = scalar::KeyCodec::with_property(index, scalar::Property::NegDelta as u8);
                let (pos, neg) = (reading.read(owner, pos)?, reading.read(owner, neg)?);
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
