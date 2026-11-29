use alloy_primitives::U256;

use crate::execution::{scalar, set};
use crate::namespace::{self, Namespace};
use crate::store::key::Key;

/// Decodes and classifies the slot keys of every CRDT type.
pub struct KeyCodec;

/// Recognizes CRDT keys and tells their deltas apart.
impl KeyCodec {
    /// Validates the namespace prefix and returns only CRDT keys with their payload.
    pub fn decode(key: U256) -> Option<(Namespace, [u8; 25])> {
        let (namespace, payload) = namespace::Codec::decode(key)?;
        match namespace {
            Namespace::U256 | Namespace::I256 | Namespace::Set => Some((namespace, payload)),
            _ => None,
        }
    }

    /// Whether `key` holds deltas, which commute, so the detector checks a pair of accesses to it
    /// only when one of them reads it: a balance, or a slot holding a CRDT's pending deltas (a
    /// scalar's PosDelta or NegDelta, or a Set's pending additions, removals and their flags).
    pub fn is_delta(key: &Key) -> bool {
        match *key {
            Key::Balance(_) => true,
            Key::Storage(_, slot) => {
                scalar::KeyCodec::is_delta(slot)
                    || set::KeyCodec::decode(slot).is_some_and(|(_, property, _)| {
                        matches!(
                            property,
                            set::Property::Added
                                | set::Property::Removed
                                | set::Property::DeltaAdded
                                | set::Property::PendingRemovals
                                | set::Property::DeltaCancelled
                        )
                    })
            }
            _ => false,
        }
    }
}

#[cfg(test)]
#[path = "tests/key.rs"]
mod tests;
