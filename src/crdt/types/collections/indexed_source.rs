//! A read-only ordered list of elements, wherever it is kept.

use crate::collections::stable_index_map::StableIndexMap;
use std::convert::Infallible;
use std::hash::Hash;

/// A read-only ordered list of elements, each found by its slot or by itself.
pub trait IndexedSource<T> {
    type Error;

    /// Returns the slot of `element`, or `None` if it is absent.
    fn position(&mut self, element: &T) -> Result<Option<u64>, Self::Error>;

    /// Returns the element in slot `index`, or `None` past the end.
    fn at(&mut self, index: u64) -> Result<Option<T>, Self::Error>;

    /// Returns the element count.
    fn len(&mut self) -> Result<u64, Self::Error>;

    /// Returns the elements in order.
    fn elements(&mut self) -> Result<Vec<T>, Self::Error>;
}

/// An in-memory list, read from its live slots; it holds no holes once compacted.
impl<T: Eq + Hash + Clone> IndexedSource<T> for StableIndexMap<T> {
    type Error = Infallible;

    /// Returns the slot of `element`'s live entry.
    fn position(&mut self, element: &T) -> Result<Option<u64>, Infallible> {
        Ok(self.index_of(element))
    }

    /// Returns the live element in slot `index`.
    fn at(&mut self, index: u64) -> Result<Option<T>, Infallible> {
        Ok(self.get_at(index).cloned())
    }

    /// Returns the live element count.
    fn len(&mut self) -> Result<u64, Infallible> {
        Ok(StableIndexMap::len(self))
    }

    /// Returns the live elements in slot order.
    fn elements(&mut self) -> Result<Vec<T>, Infallible> {
        Ok(self.iter_live().cloned().collect())
    }
}
