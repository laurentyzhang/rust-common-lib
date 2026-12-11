//! Elements in slots `0..Length` of an owner's storage, found by index or by element; a removal
//! leaves a hole.

use std::cell::RefCell;
use std::fmt::Debug;

use alloy_primitives::{Address, U256};

use super::property::{Cached, Pending, Persistent};
use super::{KeyCodec, Property};
use crate::common::codec;
use crate::crdt::collections::IndexedSource;
use crate::store::{self, SlotStore};

/// The properties of a map's keys: its two maps and its three words.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    pub index: Property,         // Index to element.
    pub position: Property,      // Element to index + 1.
    pub length: Property,        // Next index; holes included.
    pub holes: Property,         // Removed count.
    pub first_removed: Property, // Lowest removed index + 1; 0 for none.
}

/// A Set's maps: its committed elements, its pending additions and its pending removals.
impl Layout {
    pub const ENTRIES: Self = Self {
        index: Property::Cached(Cached::Index),
        position: Property::Cached(Cached::Position),
        length: Property::Persistent(Persistent::Length),
        holes: Property::Cached(Cached::Holes),
        first_removed: Property::Cached(Cached::FirstRemoved),
    };
    pub const ADDED: Self = Self {
        index: Property::Pending(Pending::DeltaAdded),
        position: Property::Pending(Pending::Added),
        length: Property::Pending(Pending::AddedLength),
        holes: Property::Pending(Pending::AddedHoles),
        first_removed: Property::Pending(Pending::AddedFirstRemoved),
    };
    pub const REMOVED: Self = Self {
        index: Property::Pending(Pending::PendingRemovals),
        position: Property::Pending(Pending::Removed),
        length: Property::Pending(Pending::RemovedLength),
        holes: Property::Pending(Pending::RemovedHoles),
        first_removed: Property::Pending(Pending::RemovedFirstRemoved),
    };

    /// The key of map `id`'s element at `index`.
    pub fn index_key(&self, id: [u8; 6], index: u64) -> Result<U256, codec::Error> {
        KeyCodec::delta(self.index, id).key(index + 1)
    }

    /// The key of `element`'s index + 1 in map `id`.
    pub fn position_key(&self, id: [u8; 6], element: U256) -> U256 {
        KeyCodec::element(self.position, id, element)
    }

    /// The key of map `id`'s word `property`.
    pub fn word_key(&self, id: [u8; 6], property: Property) -> U256 {
        KeyCodec::encode(id, property, [0; 16])
    }
}

/// Elements of a Set, each with its index, looked up either way in one store: `index` (index to
/// element) and `position` (element to index + 1). A removed element keeps its `index` slot; a slot
/// is live only while `position` points back to it.
/// The store sits in a `RefCell` so reads work through `&self`.
pub struct IndexedElements<S> {
    storage: RefCell<S>,
    owner: Address,
    id: [u8; 6],
    layout: Layout,
}

/// Inserts, removals and compaction over the store.
impl<S: SlotStore> IndexedElements<S>
where
    S::Error: Debug,
{
    /// Returns map `id` in `owner`'s storage, keyed by `layout`.
    pub fn new(storage: S, owner: Address, id: [u8; 6], layout: Layout) -> Self {
        Self {
            storage: RefCell::new(storage),
            owner,
            id,
            layout,
        }
    }

    /// Returns `element` if it is live.
    pub fn get(&self, element: &U256) -> Result<Option<U256>, store::Error> {
        Ok(self.index_of(element)?.map(|_| *element))
    }

    /// Returns `element`'s index; a position past the length is one `reset` left behind.
    pub fn index_of(&self, element: &U256) -> Result<Option<u64>, store::Error> {
        let position = Self::index(self.read(self.position_key(*element))?)?;
        let Some(index) = position.checked_sub(1) else {
            return Ok(None);
        };
        Ok((index < self.span()?).then_some(index))
    }

    /// Returns the live element at `index`, or `None` for a hole or past the end.
    pub fn get_at(&self, index: u64) -> Result<Option<U256>, store::Error> {
        if index >= self.span()? {
            return Ok(None);
        }
        let element = self.read(self.index_key(index)?)?;
        Ok((self.read(self.position_key(element))? == U256::from(index + 1)).then_some(element))
    }

    /// Returns the index span, holes included.
    pub fn span(&self) -> Result<u64, store::Error> {
        Ok(Self::index(self.read(self.word_key(self.layout.length))?)?)
    }

    /// Returns the element written at `index`, live or a hole.
    pub fn stored_at(&self, index: u64) -> Result<U256, store::Error> {
        self.read(self.index_key(index)?)
    }

    /// Applies removals, then additions.
    pub fn apply_delta(&mut self, removed: &[U256], added: &[U256]) -> Result<(), store::Error> {
        for &element in removed {
            self.remove(element)?;
        }
        for &element in added {
            // Clear the position `reset` left behind for the slot this element may take.
            let end = self.span()?;
            let position = self.position_key(self.stored_at(end)?);
            if self.read(position)? == U256::from(end + 1) {
                self.write(position, U256::ZERO)?;
            }
            self.insert(element)?;
        }
        Ok(())
    }

    /// Appends `element`; returns its index, or `None` if present.
    pub fn insert(&mut self, element: U256) -> Result<Option<u64>, store::Error> {
        if self.index_of(&element)?.is_some() {
            return Ok(None);
        }
        let index = self.span()?;
        self.write(self.index_key(index)?, element)?;
        self.write(self.position_key(element), U256::from(index + 1))?;
        self.write(self.word_key(self.layout.length), U256::from(index + 1))?;
        Ok(Some(index))
    }

    /// Removes `element`, leaving its slot as a hole; returns its index.
    pub fn remove(&mut self, element: U256) -> Result<Option<u64>, store::Error> {
        let Some(index) = self.index_of(&element)? else {
            return Ok(None);
        };
        self.write(self.position_key(element), U256::ZERO)?;
        let holes = self.word_key(self.layout.holes);
        let count = self.read(holes)?;
        self.write(holes, count + U256::from(1))?;
        let first = self.word_key(self.layout.first_removed);
        let lowest = Self::index(self.read(first)?)?;
        if lowest == 0 || index + 1 < lowest {
            self.write(first, U256::from(index + 1))?;
        }
        Ok(Some(index))
    }

    /// Closes the holes, renumbering the live elements after the first removed one.
    pub fn compact(&mut self) -> Result<(), store::Error> {
        let first = self.word_key(self.layout.first_removed);
        let Some(start) = Self::index(self.read(first)?)?.checked_sub(1) else {
            return Ok(());
        };
        let end = self.span()?;
        let mut next = start;
        for at in start..end {
            let element = self.read(self.index_key(at)?)?;
            let position = self.position_key(element);
            if self.read(position)? != U256::from(at + 1) {
                continue;
            }
            self.write(self.index_key(next)?, element)?;
            self.write(position, U256::from(next + 1))?;
            next += 1;
        }
        for at in next..end {
            self.write(self.index_key(at)?, U256::ZERO)?;
        }
        self.write(self.word_key(self.layout.length), U256::from(next))?;
        self.write(self.word_key(self.layout.holes), U256::ZERO)?;
        self.write(first, U256::ZERO)
    }

    /// Empties the map, zeroing every slot it used.
    pub fn clear(&mut self) -> Result<(), store::Error> {
        for at in 0..self.span()? {
            let key = self.index_key(at)?;
            let position = self.position_key(self.read(key)?);
            if self.read(position)? == U256::from(at + 1) {
                self.write(position, U256::ZERO)?;
            }
            self.write(key, U256::ZERO)?;
        }
        self.reset()
    }

    /// Drops every element by zeroing the three words; the elements' own slots stay behind, past
    /// the length.
    pub fn reset(&mut self) -> Result<(), store::Error> {
        for word in [
            self.layout.length,
            self.layout.holes,
            self.layout.first_removed,
        ] {
            self.write(self.word_key(word), U256::ZERO)?;
        }
        Ok(())
    }

    /// Reads one of the owner's words.
    fn read(&self, key: U256) -> Result<U256, store::Error> {
        self.storage
            .borrow_mut()
            .read(self.owner, key)
            .map_err(store::Error::database)
    }

    /// Writes one of the owner's words.
    fn write(&mut self, key: U256, value: U256) -> Result<(), store::Error> {
        self.storage
            .get_mut()
            .write(self.owner, key, value)
            .map_err(store::Error::database)
    }

    /// The key of index `index`'s element.
    fn index_key(&self, index: u64) -> Result<U256, codec::Error> {
        self.layout.index_key(self.id, index)
    }

    /// The key of `element`'s index + 1.
    fn position_key(&self, element: U256) -> U256 {
        self.layout.position_key(self.id, element)
    }

    /// The key of a map-wide word.
    fn word_key(&self, property: Property) -> U256 {
        self.layout.word_key(self.id, property)
    }

    /// A stored count or index as a `u64`.
    fn index(word: U256) -> Result<u64, codec::Error> {
        u64::try_from(word).map_err(|_| codec::Error::Invalid)
    }
}

/// A list in the owner's storage; holds no holes once compacted.
impl<S: SlotStore> IndexedSource<U256> for IndexedElements<S>
where
    S::Error: Debug,
{
    type Error = store::Error;

    /// Returns `element`'s index.
    fn position(&mut self, element: &U256) -> Result<Option<u64>, store::Error> {
        self.index_of(element)
    }

    /// Returns the live element at `index`.
    fn at(&mut self, index: u64) -> Result<Option<U256>, store::Error> {
        self.get_at(index)
    }

    /// Returns the live element count.
    fn len(&mut self) -> Result<u64, store::Error> {
        let holes = Self::index(self.read(self.word_key(self.layout.holes))?)?;
        Ok(self.span()? - holes)
    }

    /// Returns the live elements in index order.
    fn elements(&mut self) -> Result<Vec<U256>, store::Error> {
        let mut elements = Vec::new();
        for index in 0..self.span()? {
            elements.extend(self.get_at(index)?);
        }
        Ok(elements)
    }
}

/// Compares the slots: the same span and the same live element in each. A failed read compares
/// unequal.
impl<S: SlotStore> PartialEq for IndexedElements<S>
where
    S::Error: Debug,
{
    /// Reads every slot of both maps and compares them.
    fn eq(&self, other: &Self) -> bool {
        let slots = |map: &Self| -> Result<Vec<Option<U256>>, store::Error> {
            (0..map.span()?).map(|index| map.get_at(index)).collect()
        };
        matches!((slots(self), slots(other)), (Ok(left), Ok(right)) if left == right)
    }
}

#[cfg(test)]
#[path = "tests/elements.rs"]
mod tests;
