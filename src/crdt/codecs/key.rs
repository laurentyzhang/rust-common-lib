use alloy_primitives::U256;

use crate::execution::{scalar, set};
use crate::namespace::{self, Namespace};
use crate::store::key::Key;

/// Decodes and classifies the slot keys of every CRDT type.
pub struct KeyCodec;

/// Recognizes CRDT keys and tells their deltas apart.
impl KeyCodec {
    /// Validates the namespace prefix and returns only CRDT keys with their payload; a Set's
    /// prefix with a layout the Set doesn't define, such as a Kv's value slot, is a plain slot.
    pub fn decode(key: U256) -> Option<(Namespace, [u8; 25])> {
        let (namespace, _, payload) = namespace::Codec::decode(key)?;
        match namespace {
            Namespace::U256 | Namespace::I256 | Namespace::U64 => Some((namespace, payload)),
            Namespace::Set => set::KeyCodec::decode(key).map(|_| (namespace, payload)),
            _ => None,
        }
    }

    /// Whether `key` holds deltas, which commute, so the detector checks a pair of accesses to it
    /// only when one of them reads it: an account field held as a scalar (balance or nonce), or a
    /// slot holding a CRDT's pending deltas (a scalar's PosDelta or NegDelta, or a Set's pending
    /// additions, removals and their flags).
    pub fn is_delta(key: &Key) -> bool {
        match *key {
            Key::Storage(_, slot) => {
                scalar::KeyCodec::is_delta(slot)
                    || scalar::KeyCodec::decode(slot)
                        .is_some_and(|(_, flag, ..)| flag != scalar::Flag::User)
                    || set::KeyCodec::decode(slot)
                        .is_some_and(|(_, layout, _)| matches!(layout, set::Layout::Pending(_)))
            }
            _ => false,
        }
    }

    /// Whether accesses to `key` can't conflict, so the detector skips them: any slot under a Set's
    /// prefix marked `Conflicts::Free`, the Set's own or a Kv's value slot.
    pub fn is_conflict_free(key: &Key) -> bool {
        match *key {
            Key::Storage(_, slot) => {
                namespace::Codec::decode(slot).is_some_and(|(namespace, conflicts, _)| {
                    namespace == Namespace::Set
                        && set::Conflicts::from_repr(conflicts) == Some(set::Conflicts::Free)
                })
            }
            _ => false,
        }
    }
}

#[cfg(test)]
#[path = "tests/key.rs"]
mod tests;
