use alloy_primitives::U256;

// Tags representing the status of a value in the CRDT.
// It is used for state conflict detection
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tag {
    Missing,  // The value is not present in the CRDT.
    Deleted,  // The value has been removed from the CRDT.
    Default,  // The value is in its default state.
    Stripped, // The value has been stripped for conflict detection.
    Unknown,  // The value's status is unknown.
}

/// A record's state: a tag, or a slot's value.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Tag(Tag),
    Value(U256),
}

/// Compares statuses for conflict detection.
impl Status {
    /// Statuses compare as they are: a slot's value is its base, its pending deltas sitting in
    /// slots of their own.
    pub fn equal_base(&self, other: &Self) -> bool {
        self == other
    }
}
