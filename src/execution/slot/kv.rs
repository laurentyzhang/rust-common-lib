use std::fmt::Debug;
use std::marker::PhantomData;

use alloy_primitives::{Address, U256};

use super::Codec;
use super::set::{self, Set};
use crate::common::codec::{self, Decodable, Encodable};
use crate::crdt::Crdt;
use crate::crdt::collections::SetDelta;
use crate::store::{self, SlotStore};

/// Byte 13 of a value slot's key: outside the Set's layouts, so the Set never reads it.
const LAYOUT: u8 = 0x40;

/// A store of `K` to `V` in one owner's storage. The keys are the elements of a Set; each value sits
/// beside its element: [Set prefix:13][LAYOUT:1][reserved:2 = 0][element hash:8][chunk:8], chunk 0
/// holding the byte length + 1, so 0 means absent and an empty value is still present.
pub struct Kv<S, K, V> {
    set: Set<S>,
    store: S,
    owner: Address,
    id: [u8; 7],
    types: PhantomData<fn(K) -> V>,
}

/// Typed gets, puts and deletes over a Set and its value slots.
impl<S: SlotStore + Copy, K: Encodable + Decodable, V: Encodable + Decodable> Kv<S, K, V>
where
    S::Error: Debug,
{
    /// Returns Kv `id` in `owner`'s storage; the conflicts byte of `id` applies to its values too.
    pub fn new(store: S, owner: Address, id: [u8; 7]) -> Self {
        Self {
            set: Set::new(store, owner, id),
            store,
            owner,
            id,
            types: PhantomData,
        }
    }

    /// Reads `key`'s value; `None` if absent.
    pub fn get(&mut self, key: &K) -> Result<Option<V>, store::Error> {
        let element = Self::element(key)?;
        if !self.set.contains(&element)? {
            return Ok(None);
        }
        self.value(element).map(Some)
    }

    /// Writes `value` under `key`, adding the key if absent.
    pub fn put(&mut self, key: &K, value: &V) -> Result<(), store::Error> {
        let element = Self::element(key)?;
        self.set.add_delta(&SetDelta {
            added: vec![element],
            removed: Vec::new(),
            place_holder: PhantomData,
        })?;
        let codec = self.codec(element);
        let length = codec.key(0)?;
        let (mut store, owner) = (self.store, self.owner);
        codec.encode(value, |slot, word| {
            let word = if slot == length {
                word + U256::ONE
            } else {
                word
            };
            store
                .write(owner, slot, word)
                .map_err(store::Error::database)
        })
    }

    /// Removes `key`, leaving its slot in the Set a hole, and clears its value; nothing is written
    /// for an absent key.
    pub fn delete(&mut self, key: &K) -> Result<(), store::Error> {
        let element = Self::element(key)?;
        if !self.set.contains(&element)? {
            return Ok(());
        }
        self.set.add_delta(&SetDelta {
            added: Vec::new(),
            removed: vec![element],
            place_holder: PhantomData,
        })?;
        let codec = self.codec(element);
        let mut store = self.store;
        let stored = store
            .read(self.owner, codec.key(0)?)
            .map_err(store::Error::database)?;
        let len = usize::try_from(stored - U256::ONE).map_err(|_| codec::Error::Invalid)?;
        for index in 0..=len.div_ceil(32) {
            store
                .write(self.owner, codec.key(index as u64)?, U256::ZERO)
                .map_err(store::Error::database)?;
        }
        Ok(())
    }

    /// Returns the Set's index span, holes included: `get_at` reads indexes below it.
    pub fn length(&mut self) -> Result<u64, store::Error> {
        self.set.length()
    }

    /// Reads the entry at index `i` of the Set; `None` for a hole or past the end.
    pub fn get_at(&mut self, i: u64) -> Result<Option<(K, V)>, store::Error> {
        let Some(element) = self.set.get_at(i)? else {
            return Ok(None);
        };
        let key = K::decode(&element.to_be_bytes::<32>())?;
        Ok(Some((key, self.value(element)?)))
    }

    /// Reads the value beside a present `element`.
    fn value(&self, element: U256) -> Result<V, store::Error> {
        let codec = self.codec(element);
        let length = codec.key(0)?;
        let (mut store, owner) = (self.store, self.owner);
        let stored = store.read(owner, length).map_err(store::Error::database)?;
        codec.decode(|slot| {
            if slot == length {
                Ok(stored - U256::ONE)
            } else {
                store.read(owner, slot).map_err(store::Error::database)
            }
        })
    }

    /// Returns `key` as its Set element: its encoding, which must be exactly one word.
    fn element(key: &K) -> Result<U256, codec::Error> {
        let bytes = key.encode();
        if bytes.len() != 32 {
            return Err(codec::Error::Invalid);
        }
        Ok(U256::from_be_slice(&bytes))
    }

    /// Returns the codec for `element`'s value: the Set's prefix, `LAYOUT`, the reserved bytes and
    /// the element hash's first 8 bytes, leaving 8 for the chunk index.
    fn codec(&self, element: U256) -> Codec {
        let mut prefix = set::KeyCodec::prefix(self.id).to_vec();
        prefix.extend_from_slice(&[LAYOUT, 0, 0]);
        prefix.extend_from_slice(&set::KeyCodec::id(element)[..8]);
        Codec::new(prefix, Vec::new())
    }
}

#[cfg(test)]
#[path = "tests/kv.rs"]
mod tests;
