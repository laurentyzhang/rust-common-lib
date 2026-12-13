use alloy_primitives::{U256, keccak256};
use strum_macros::FromRepr;

use super::layout::{Cached, Layout, Persistent};
use crate::execution;
use crate::namespace::{self, Namespace, codec::PREFIX_LEN};

/// Whether the conflict detector checks a Set's keys, carried in the prefix's flag byte, the first
/// byte of its ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq, FromRepr)]
#[repr(u8)]
pub enum Conflicts {
    Possible = 0, // Accesses can conflict; the detector checks them.
    Free = 1,     // Accesses can't conflict; the detector skips them.
}

/// Where a Set's ID starts: at the prefix's flag byte.
const SET_ID_AT: usize = PREFIX_LEN - 1;
const SET_ID_LEN: usize = 7;
/// Where the layout byte, the reserved bytes and the 16-byte ID sit.
const LAYOUT_AT: usize = SET_ID_AT + SET_ID_LEN;
const RESERVED_AT: usize = LAYOUT_AT + 1;
const ID_AT: usize = RESERVED_AT + 2;

/// Layout: [namespace prefix:7, conflicts byte in its last byte][6 bytes][layout:1][reserved:2]
/// [element hash or index:16]. A Set's ID is the conflicts byte and the 6 bytes after it, so Sets
/// that differ in it never share a key. The owner is the slot's account.
pub struct KeyCodec;

/// Building and reading Set slot keys.
impl KeyCodec {
    /// Returns the first 13 bytes of every key of Set `set`: the namespace prefix, whose flag byte
    /// is the set ID's first, then the set ID's other 6 bytes.
    pub fn prefix(set: [u8; 7]) -> [u8; LAYOUT_AT] {
        let mut prefix = [0; LAYOUT_AT];
        prefix[..PREFIX_LEN].copy_from_slice(&namespace::Codec::encode(Namespace::Set, set[0]));
        prefix[PREFIX_LEN..].copy_from_slice(&set[1..]);
        prefix
    }

    /// Builds a Set slot key from its set ID, layout and 16-byte ID; the reserved bytes are zero.
    pub fn encode(set: [u8; 7], layout: Layout, id: [u8; 16]) -> U256 {
        let mut bytes = [0; 32];
        bytes[..LAYOUT_AT].copy_from_slice(&Self::prefix(set));
        bytes[LAYOUT_AT] = layout.byte();
        bytes[ID_AT..].copy_from_slice(&id);
        U256::from_be_bytes(bytes)
    }

    /// Derives a contract Set's private ID from the caller's set key, keeping the format private;
    /// its accesses can conflict.
    pub fn derive_key(set: U256) -> [u8; 7] {
        let mut id = [Conflicts::Possible as u8; SET_ID_LEN];
        id[1..].copy_from_slice(&keccak256(set.to_be_bytes::<32>())[..SET_ID_LEN - 1]);
        id
    }

    /// Builds the slot key holding a set's span: its next index, holes included.
    pub fn span(set: [u8; 7]) -> U256 {
        Self::encode(set, Layout::Persistent(Persistent::Span), [0; 16])
    }

    /// Builds the slot key holding the first element of a set's list (compact format).
    pub fn head(set: [u8; 7]) -> U256 {
        Self::encode(set, Layout::Persistent(Persistent::Head), [0; 16])
    }

    /// Builds the slot key holding the last element of a set's list (compact format).
    pub fn tail(set: [u8; 7]) -> U256 {
        Self::encode(set, Layout::Persistent(Persistent::Tail), [0; 16])
    }

    /// Builds the slot key standing for all of a set's committed elements.
    pub fn committed(set: [u8; 7]) -> U256 {
        Self::encode(set, Layout::Persistent(Persistent::Committed), [0; 16])
    }

    /// Builds the slot key standing for all of a set's members, committed and pending.
    pub fn members(set: [u8; 7]) -> U256 {
        Self::encode(set, Layout::Persistent(Persistent::Members), [0; 16])
    }

    /// Builds the slot key marking a set as expanded into the indexed format.
    pub fn indexed(set: [u8; 7]) -> U256 {
        Self::encode(set, Layout::Cached(Cached::Indexed), [0; 16])
    }

    /// Builds the slot key of a per-element layout (Node, Added, Removed, Position), keyed by the
    /// element's hash.
    pub fn element(layout: Layout, set: [u8; 7], element: U256) -> U256 {
        Self::encode(set, layout, Self::id(element))
    }

    /// Returns an element's 16-byte ID in its per-element keys: its hash's first 16 bytes.
    pub fn id(element: U256) -> [u8; 16] {
        keccak256(element.to_be_bytes::<32>())[..16]
            .try_into()
            .unwrap()
    }

    /// Returns the codec storing one log (DeltaAdded, PendingRemovals or Index):
    /// [namespace prefix:6][set ID:7][layout:1][reserved:2 = 0][index:16].
    pub fn delta(layout: Layout, set: [u8; 7]) -> execution::Codec {
        let mut prefix = Self::prefix(set).to_vec();
        prefix.extend_from_slice(&[layout.byte(), 0, 0]);
        execution::Codec::new(prefix, Vec::new())
    }

    /// Returns the set ID, layout and 16-byte ID of a key, rejecting other namespaces, undefined
    /// conflicts bytes and layouts, and non-zero reserved bytes.
    pub fn decode(key: U256) -> Option<([u8; 7], Layout, [u8; 16])> {
        let (namespace, conflicts, _) = namespace::Codec::decode(key)?;
        let bytes = key.to_be_bytes::<32>();
        if namespace != Namespace::Set
            || Conflicts::from_repr(conflicts).is_none()
            || bytes[RESERVED_AT..ID_AT] != [0, 0]
        {
            return None;
        }
        Some((
            bytes[SET_ID_AT..LAYOUT_AT].try_into().ok()?,
            Layout::from_byte(bytes[LAYOUT_AT])?,
            bytes[ID_AT..].try_into().ok()?,
        ))
    }
}
