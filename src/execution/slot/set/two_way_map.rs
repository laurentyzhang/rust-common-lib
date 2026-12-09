//! Elements in slots `0..Length` of an owner's storage, found by index or by element; a removal
//! leaves a hole.

use std::fmt::Debug;

use alloy_primitives::{Address, U256};

use super::property::Cached;
use super::{KeyCodec, Property};
use crate::common::codec;
use crate::crdt::collections::IndexedSource;
use crate::store::{self, SlotStore};

/// Two maps in one store: `Index` (index to element) and `Position` (element to index + 1). A
/// removed element keeps its `Index` slot; a slot is live only while `Position` points back to it.
pub struct TwoWayHashMap<S> {
    storage: S,
    owner: Address,
    id: [u8; 6],
}

/// Inserts, removals and compaction over the store.
impl<S: SlotStore> TwoWayHashMap<S>
where
    S::Error: Debug,
{
    /// Returns map `id` in `owner`'s storage.
    pub fn new(storage: S, owner: Address, id: [u8; 6]) -> Self {
        Self { storage, owner, id }
    }

    /// Appends `element`; returns its index, or `None` if present.
    pub fn insert(&mut self, element: U256) -> Result<Option<u64>, store::Error> {
        let position = self.position_key(element);
        if !self.read(position)?.is_zero() {
            return Ok(None);
        }
        let length = KeyCodec::length(self.id);
        let index = Self::index(self.read(length)?)?;
        self.write(self.index_key(index)?, element)?;
        self.write(position, U256::from(index + 1))?;
        self.write(length, U256::from(index + 1))?;
        Ok(Some(index))
    }

    /// Removes `element`, leaving its slot as a hole; returns its index.
    pub fn remove(&mut self, element: U256) -> Result<Option<u64>, store::Error> {
        let position = self.position_key(element);
        let stored = Self::index(self.read(position)?)?;
        if stored == 0 {
            return Ok(None);
        }
        self.write(position, U256::ZERO)?;
        let holes = self.word_key(Cached::Holes);
        let count = self.read(holes)?;
        self.write(holes, count + U256::from(1))?;
        let first = self.word_key(Cached::FirstRemoved);
        let lowest = Self::index(self.read(first)?)?;
        if lowest == 0 || stored < lowest {
            self.write(first, U256::from(stored))?;
        }
        Ok(Some(stored - 1))
    }

    /// Closes the holes, renumbering the live elements after the first removed one.
    pub fn compact(&mut self) -> Result<(), store::Error> {
        let first = self.word_key(Cached::FirstRemoved);
        let Some(start) = Self::index(self.read(first)?)?.checked_sub(1) else {
            return Ok(());
        };
        let length = KeyCodec::length(self.id);
        let end = Self::index(self.read(length)?)?;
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
        self.write(length, U256::from(next))?;
        self.write(self.word_key(Cached::Holes), U256::ZERO)?;
        self.write(first, U256::ZERO)
    }

    /// Reads one of the owner's words.
    fn read(&mut self, key: U256) -> Result<U256, store::Error> {
        self.storage
            .read(self.owner, key)
            .map_err(store::Error::database)
    }

    /// Writes one of the owner's words.
    fn write(&mut self, key: U256, value: U256) -> Result<(), store::Error> {
        self.storage
            .write(self.owner, key, value)
            .map_err(store::Error::database)
    }

    /// The key of index `index`'s element.
    fn index_key(&self, index: u64) -> Result<U256, codec::Error> {
        KeyCodec::delta(Property::Cached(Cached::Index), self.id).key(index + 1)
    }

    /// The key of `element`'s index + 1.
    fn position_key(&self, element: U256) -> U256 {
        KeyCodec::element(Property::Cached(Cached::Position), self.id, element)
    }

    /// The key of a map-wide word.
    fn word_key(&self, property: Cached) -> U256 {
        KeyCodec::encode(self.id, Property::Cached(property), [0; 16])
    }

    /// A stored count or index as a `u64`.
    fn index(word: U256) -> Result<u64, codec::Error> {
        u64::try_from(word).map_err(|_| codec::Error::Invalid)
    }
}

/// A list in the owner's storage; holds no holes once compacted.
impl<S: SlotStore> IndexedSource<U256> for TwoWayHashMap<S>
where
    S::Error: Debug,
{
    type Error = store::Error;

    /// Returns `element`'s index.
    fn position(&mut self, element: &U256) -> Result<Option<u64>, store::Error> {
        let stored = Self::index(self.read(self.position_key(*element))?)?;
        Ok(stored.checked_sub(1))
    }

    /// Returns the live element at `index`.
    fn at(&mut self, index: u64) -> Result<Option<U256>, store::Error> {
        if index >= Self::index(self.read(KeyCodec::length(self.id))?)? {
            return Ok(None);
        }
        let element = self.read(self.index_key(index)?)?;
        Ok((self.position(&element)? == Some(index)).then_some(element))
    }

    /// Returns the live element count.
    fn len(&mut self) -> Result<u64, store::Error> {
        let length = Self::index(self.read(KeyCodec::length(self.id))?)?;
        Ok(length - Self::index(self.read(self.word_key(Cached::Holes))?)?)
    }

    /// Returns the live elements in index order.
    fn elements(&mut self) -> Result<Vec<U256>, store::Error> {
        let length = Self::index(self.read(KeyCodec::length(self.id))?)?;
        let mut elements = Vec::new();
        for index in 0..length {
            elements.extend(self.at(index)?);
        }
        Ok(elements)
    }
}

#[cfg(test)]
#[path = "tests/two_way_map.rs"]
mod tests;
