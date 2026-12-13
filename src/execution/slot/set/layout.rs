//! Set slot layouts, grouped by how long their slots live.

/// What a Set slot holds, in byte 13 of a slot key: the high nibble is the group, the low nibble
/// the field. Other bytes there belong to other types' slots, such as Kv's values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Layout {
    Persistent(Persistent), // The committed list; the only group that reaches MDBX.
    Pending(Pending),       // The block's changes; applied at block end.
    Cached(Cached),         // The cache's array; never reaches MDBX.
}

/// The committed elements: a key for them all, then the compact format's linked list, kept in MDBX.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Persistent {
    Committed = 0x10, // All the committed elements, in conflict records; holds no value.
    Span = 0x11,      // Next index, holes included (none once committed); 0 once pruned.
    Head = 0x12,      // First element of the list.
    Tail = 0x13,      // Last element of the list.
    Node = 0x14,      // Element after x; empty for Tail, and an empty Node before Tail means 0.
    Members = 0x15, // All the members, committed and pending, in conflict records; holds no value.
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
    AddedSpan = 0x24,
    AddedHoles = 0x25,
    AddedFirstRemoved = 0x26,
    // PendingRemovals' words, the same three.
    RemovedSpan = 0x27,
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

/// Converting a layout to and from its key byte.
impl Layout {
    /// Returns the byte the layout takes in a slot key.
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
