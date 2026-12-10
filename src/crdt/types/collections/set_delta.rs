//! Pending changes of the set CRDT.

use crate::collections::stable_index_map::StableIndexMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::marker::PhantomData;

/// Pending changes to a set: additions in insertion order (cancelled ones leave holes) in `A`, and
/// removals in `R`. In memory, additions are keyed by their element's ID.
#[derive(Clone, Debug, PartialEq)]
pub struct SetDelta<T, A = StableIndexMap<[u8; 16], T>, R = HashSet<T>>
where
    T: Eq + Hash,
{
    pub(crate) added: A,
    pub(crate) removed: R,
    pub(crate) place_holder: PhantomData<T>, // Ties `T` to the delta when `A` and `R` do not name it.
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
            place_holder: PhantomData,
        }
    }
}
