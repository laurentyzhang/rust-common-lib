use alloy_primitives::{U256, keccak256};

use super::property::{Cached, Persistent, Property};
use crate::execution;
use crate::namespace::{self, Namespace, codec::PREFIX_LEN};

const SET_ID_LEN: usize = 6;
const ID_END: usize = PREFIX_LEN + SET_ID_LEN + 1 + 16;

/// Layout: [namespace prefix:7][set ID:6][property:1][element hash or index:16][reserved:2].
/// The owner is the slot's account; set IDs are private hashes of the caller's set key.
pub struct KeyCodec;

impl KeyCodec {
    /// Builds a Set slot key from its set ID, property and 16-byte ID; the reserved bytes are zero.
    pub fn encode(set: [u8; 6], property: Property, id: [u8; 16]) -> U256 {
        let mut bytes = [0; 32];
        bytes[..PREFIX_LEN].copy_from_slice(&namespace::Codec::encode(Namespace::Set, 0));
        bytes[PREFIX_LEN..PREFIX_LEN + SET_ID_LEN].copy_from_slice(&set);
        bytes[PREFIX_LEN + SET_ID_LEN] = property.byte();
        bytes[PREFIX_LEN + SET_ID_LEN + 1..ID_END].copy_from_slice(&id);
        U256::from_be_bytes(bytes)
    }

    /// Derives a set's private 6-byte ID from the caller's set key, keeping the format private.
    pub fn derive_key(set: U256) -> [u8; 6] {
        keccak256(set.to_be_bytes::<32>())[..SET_ID_LEN]
            .try_into()
            .unwrap()
    }

    /// Builds the slot key holding a set's span: its next index, holes included.
    pub fn span(set: [u8; 6]) -> U256 {
        Self::encode(set, Property::Persistent(Persistent::Span), [0; 16])
    }

    /// Builds the slot key holding the first element of a set's list (compact format).
    pub fn head(set: [u8; 6]) -> U256 {
        Self::encode(set, Property::Persistent(Persistent::Head), [0; 16])
    }

    /// Builds the slot key holding the last element of a set's list (compact format).
    pub fn tail(set: [u8; 6]) -> U256 {
        Self::encode(set, Property::Persistent(Persistent::Tail), [0; 16])
    }

    /// Builds the slot key standing for all of a set's committed elements.
    pub fn committed(set: [u8; 6]) -> U256 {
        Self::encode(set, Property::Persistent(Persistent::Committed), [0; 16])
    }

    /// Builds the slot key marking a set as expanded into the indexed format.
    pub fn indexed(set: [u8; 6]) -> U256 {
        Self::encode(set, Property::Cached(Cached::Indexed), [0; 16])
    }

    /// Builds the slot key of a per-element property (Node, Added, Removed, Position), keyed by the element's hash.
    pub fn element(property: Property, set: [u8; 6], element: U256) -> U256 {
        Self::encode(set, property, Self::id(element))
    }

    /// Returns an element's 16-byte ID in its per-element keys: its hash's first 16 bytes.
    pub fn id(element: U256) -> [u8; 16] {
        keccak256(element.to_be_bytes::<32>())[..16]
            .try_into()
            .unwrap()
    }

    /// Returns the codec storing one log (DeltaAdded, PendingRemovals or Index):
    /// [namespace prefix:7][set ID:6][property:1][index:16][reserved:2 = 0].
    pub fn delta(property: Property, set: [u8; 6]) -> execution::Codec {
        let mut prefix = namespace::Codec::encode(Namespace::Set, 0).to_vec();
        prefix.extend_from_slice(&set);
        prefix.push(property.byte());
        execution::Codec::new(prefix, vec![0, 0])
    }

    /// Returns the set ID, property and 16-byte ID of a key, rejecting other namespaces,
    /// undefined properties and non-zero flag or reserved bytes.
    pub fn decode(key: U256) -> Option<([u8; 6], Property, [u8; 16])> {
        let (namespace, flag, _) = namespace::Codec::decode(key)?;
        let bytes = key.to_be_bytes::<32>();
        if namespace != Namespace::Set || flag != 0 || bytes[ID_END..] != [0, 0] {
            return None;
        }
        Some((
            bytes[PREFIX_LEN..PREFIX_LEN + SET_ID_LEN].try_into().ok()?,
            Property::from_byte(bytes[PREFIX_LEN + SET_ID_LEN])?,
            bytes[PREFIX_LEN + SET_ID_LEN + 1..ID_END].try_into().ok()?,
        ))
    }
}
