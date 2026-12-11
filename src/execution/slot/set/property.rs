//! Set slot fields, grouped by how long their slots live.

/// A Set slot's field, in byte 13 of a slot key: the high nibble is the group, the low nibble the
/// field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Property {
    Persistent(Persistent), // The committed list; the only group that reaches MDBX.
    Pending(Pending),       // The block's changes; applied at block end.
    Cached(Cached),         // The cache's array; never reaches MDBX.
}

/// The committed elements: a key for them all, then the compact format's linked list, kept in MDBX.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Persistent {
    Committed = 0x10, // All the committed elements, in conflict records; holds no value.
    Length = 0x11,    // Live element count, in both formats; 0 once the block prunes the set.
    Head = 0x12,      // First element of the list.
    Tail = 0x13,      // Last element of the list.
    Node = 0x14,      // Element after x; empty for Tail, and an empty Node before Tail means 0.
}

/// Pending changes of the block; applied at block end.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Pending {
    Added = 0x20,   // Position + 1 of an added element in DeltaAdded.
    Removed = 0x21, // Position + 1 of a removed element in PendingRemovals.
    // Additions log, one element per word; a removed one keeps its word.
    DeltaAdded = 0x22,
    PendingRemovals = 0x23, // Removals of indexed or added elements, one per word.
    // DeltaAdded's words: next index (holes included), removed count, lowest removed index + 1.
    AddedLength = 0x24,
    AddedHoles = 0x25,
    AddedFirstRemoved = 0x26,
    // PendingRemovals' words, the same three.
    RemovedLength = 0x27,
    RemovedHoles = 0x28,
    RemovedFirstRemoved = 0x29,
}

/// Indexed format: an array, kept in the cache; never reaches MDBX.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Cached {
    Index = 0x30,    // Elements in order, one per word.
    Position = 0x31, // Position + 1 of an element in Index.
    Indexed = 0x32,  // Marks the set as expanded.
    // Removed elements of the levels above that keep their slots; read through the pending
    // changes, never stored.
    Holes = 0x33,
    FirstRemoved = 0x34, // Lowest removed index + 1 of an IndexedElements; 0 for none.
}

/// Converting a property to and from its key byte.
impl Property {
    /// Returns the byte the property takes in a slot key.
    pub(super) fn byte(self) -> u8 {
        match self {
            Self::Persistent(field) => field as u8,
            Self::Pending(field) => field as u8,
            Self::Cached(field) => field as u8,
        }
    }

    /// Reads a key byte: the high nibble picks the group, whose enum checks the field.
    pub(super) fn from_byte(byte: u8) -> Option<Self> {
        match byte >> 4 {
            1 => Persistent::from_repr(byte).map(Self::Persistent),
            2 => Pending::from_repr(byte).map(Self::Pending),
            3 => Cached::from_repr(byte).map(Self::Cached),
            _ => None,
        }
    }
}
