//! Set slot fields, grouped by how long their slots live.

/// A Set slot's field, in byte 13 of a slot key: the high nibble is the group, the low nibble the
/// field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Property {
    Persistent(Persistent), // The committed list; the only group that reaches MDBX.
    Pending(Pending),       // The block's removals; applied at block end.
    Cached(Cached),         // The cache's array; never reaches MDBX.
}

/// The committed elements: a key for them all, then the compact format's linked list, kept in MDBX.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Persistent {
    Committed = 0x10, // All the committed elements; holds no value.
    Length = 0x11, // Element count: the span during a block, holes included; live once committed.
    Head = 0x12,   // First element of the list.
    Tail = 0x13,   // Last element of the list.
    Node = 0x14,   // Element after x; empty for Tail, and an empty Node before Tail means 0.
}

/// Removals of the block; applied at block end. Additions go straight into the index.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Pending {
    Removed = 0x21, // 1 while the element is removed; it keeps its position as a hole.
}

/// Indexed format: an array, kept in the cache and extended by the block's additions; never
/// reaches MDBX.
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum_macros::FromRepr)]
#[repr(u8)]
pub enum Cached {
    Index = 0x30,    // Elements in order, one per word.
    Position = 0x31, // Position + 1 of an element in Index.
    Indexed = 0x32,  // Marks the set as expanded.
    Holes = 0x33,    // Removed elements keeping their positions during a block; none once
                     // committed.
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
