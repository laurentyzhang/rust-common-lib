//! The Set: the contract calls on a caller-owned Set, over its index and its removal marks.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_primitives::{Address, U256};

use super::property::{Cached, Pending};
use super::{KeyCodec, Property};
use crate::store::SlotStore;

/// A Set of `U256` elements in its owner's storage, in the indexed format: insert appends, remove
/// marks `Removed` and leaves a hole, re-insert restores in place.
/// - [`KeyCodec`], [`property`](super::property): slot layout.
/// - [`Applier`](super::Applier), [`Delta`](super::Delta): merge accepted states' calls.
/// - [`Converter`](super::Converter): format conversion and block-end apply.
pub struct Set<S> {
    /// The slots the Set's words are read from and written to.
    storage: S,
    /// The account whose storage holds the Set.
    owner: Address,
    /// The Set's ID; every element belongs to it.
    id: [u8; 6],
}

/// The contract calls on a Set, over the index and the removal marks.
impl<S: SlotStore> Set<S>
where
    S::Error: Debug,
{
    /// Returns the Set `id` in `owner`'s storage.
    pub fn new(storage: S, owner: Address, id: [u8; 6]) -> Self {
        Self { storage, owner, id }
    }

    /// Stages inserting `element`: a removed one is restored in its position, an absent one is
    /// appended. Returns whether the Set changed.
    pub fn insert(&mut self, element: U256) -> Result<bool, store::Error> {
        let id = KeyCodec::id(element);
        if self.restore(id)? {
            return Ok(true);
        }

        let position = KeyCodec::encode(self.id, Property::Cached(Cached::Position), id);
        if !self
            .storage
            .read(self.owner, position)
            .map_err(store::Error::database)?
            .is_zero()
        {
            return Ok(false);
        }

        // Append past the span; the position records where.
        let length = KeyCodec::length(self.id);
        let at = self
            .storage
            .read(self.owner, length)
            .map_err(store::Error::database)?
            + U256::from(1);
        let index = KeyCodec::delta(Property::Cached(Cached::Index), self.id);
        let key = index.key(u64::try_from(at).map_err(|_| codec::Error::Invalid)?)?;
        self.storage
            .write(self.owner, key, element)
            .map_err(store::Error::database)?;
        self.storage
            .write(self.owner, length, at)
            .map_err(store::Error::database)?;
        self.storage
            .write(self.owner, position, at)
            .map_err(store::Error::database)?;
        Ok(true)
    }

    /// Stages removing a live `element`; it keeps its position as a hole. Returns whether the Set
    /// changed.
    pub fn remove(&mut self, element: U256) -> Result<bool, store::Error> {
        self.remove_id(KeyCodec::id(element))
    }

    /// Removes the live element with ID `id`: marks it `Removed` and counts its hole. Returns
    /// whether the Set changed.
    pub(super) fn remove_id(&mut self, id: [u8; 16]) -> Result<bool, store::Error> {
        let position = KeyCodec::encode(self.id, Property::Cached(Cached::Position), id);
        let removed = KeyCodec::encode(self.id, Property::Pending(Pending::Removed), id);
        if self
            .storage
            .read(self.owner, position)
            .map_err(store::Error::database)?
            .is_zero()
            || !self
                .storage
                .read(self.owner, removed)
                .map_err(store::Error::database)?
                .is_zero()
        {
            return Ok(false);
        }
        let holes = KeyCodec::encode(self.id, Property::Cached(Cached::Holes), [0; 16]);
        let count = self
            .storage
            .read(self.owner, holes)
            .map_err(store::Error::database)?;
        self.storage
            .write(self.owner, removed, U256::from(1))
            .map_err(store::Error::database)?;
        self.storage
            .write(self.owner, holes, count + U256::from(1))
            .map_err(store::Error::database)?;
        Ok(true)
    }

    /// Restores the removed element with ID `id` in its position: clears its mark and its hole.
    /// Returns whether it was removed.
    pub(super) fn restore(&mut self, id: [u8; 16]) -> Result<bool, store::Error> {
        let removed = KeyCodec::encode(self.id, Property::Pending(Pending::Removed), id);
        if self
            .storage
            .read(self.owner, removed)
            .map_err(store::Error::database)?
            .is_zero()
        {
            return Ok(false);
        }
        let holes = KeyCodec::encode(self.id, Property::Cached(Cached::Holes), [0; 16]);
        let count = self
            .storage
            .read(self.owner, holes)
            .map_err(store::Error::database)?;
        self.storage
            .write(self.owner, removed, U256::ZERO)
            .map_err(store::Error::database)?;
        self.storage
            .write(self.owner, holes, count - U256::from(1))
            .map_err(store::Error::database)?;
        Ok(true)
    }

    /// Returns whether `element` is live: it has a position and is not removed.
    pub fn contains(&mut self, element: U256) -> Result<bool, store::Error> {
        let [position, removed] = [
            Property::Cached(Cached::Position),
            Property::Pending(Pending::Removed),
        ]
        .map(|property| KeyCodec::element(property, self.id, element));
        Ok(!self
            .storage
            .read(self.owner, position)
            .map_err(store::Error::database)?
            .is_zero()
            && self
                .storage
                .read(self.owner, removed)
                .map_err(store::Error::database)?
                .is_zero())
    }

    /// Returns the Set's span: `Length`, the removed elements' positions included until the
    /// block's commit.
    pub fn length(&mut self) -> Result<U256, store::Error> {
        self.storage
            .read(self.owner, KeyCodec::length(self.id))
            .map_err(store::Error::database)
    }

    /// Returns the Set's live element count: its span less its holes.
    pub fn count_live(&mut self) -> Result<U256, store::Error> {
        let holes = KeyCodec::encode(self.id, Property::Cached(Cached::Holes), [0; 16]);
        Ok(self.length()?
            - self
                .storage
                .read(self.owner, holes)
                .map_err(store::Error::database)?)
    }

    /// Returns the element in position `index`, from 0; `None` for a removed element or past the
    /// span.
    pub fn at(&mut self, index: U256) -> Result<Option<U256>, store::Error> {
        if index >= self.length()? {
            return Ok(None);
        }
        let at = u64::try_from(index).map_err(|_| codec::Error::Invalid)?;
        let entries = KeyCodec::delta(Property::Cached(Cached::Index), self.id);
        let element = self
            .storage
            .read(self.owner, entries.key(at + 1)?)
            .map_err(store::Error::database)?;
        let removed = KeyCodec::element(Property::Pending(Pending::Removed), self.id, element);
        Ok(self
            .storage
            .read(self.owner, removed)
            .map_err(store::Error::database)?
            .is_zero()
            .then_some(element))
    }
}
