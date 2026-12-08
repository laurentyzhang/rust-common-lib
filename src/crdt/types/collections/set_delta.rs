//! Pending changes of the set CRDT.

use crate::collections::stable_index_map::StableIndexMap;
use std::collections::HashSet;
use std::hash::Hash;

/// Pending changes to a set: additions in insertion order keyed by their element's ID (cancelled
/// ones leave holes) and removals in a hash set.
#[derive(Clone, Debug, PartialEq)]
pub struct SetDelta<T>
where
    T: Eq + Hash,
{
    pub(crate) added: StableIndexMap<[u8; 16], T>,
    pub(crate) removed: HashSet<T>,
}

impl<T> Default for SetDelta<T>
where
    T: Eq + Hash,
{
    /// Creates an empty delta.
    fn default() -> Self {
        Self {
            added: StableIndexMap::new(0),
            removed: HashSet::new(),
        }
    }
}
