//! A Set's pending changes kept apart from its committed elements, answering reads of its slots as
//! if they were applied.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::{Indexer, KeyCodec, Property};
use crate::execution::slot::database;
use crate::store::SlotStore;

/// One Set's pending changes over its committed elements, sorted to answer slot reads as the Set
/// with them applied would: the removals leave, then the additions follow in their order.
#[derive(Debug, Default)]
pub struct Pending {
    /// The committed element count.
    committed: u64,
    /// The committed positions of the removed elements, ascending.
    removed: Vec<u64>,
    /// Each removed position less the removals before it, never decreasing.
    shifted: Vec<u64>,
    /// The uncancelled additions in order.
    added: Vec<U256>,
    /// Each addition's rank, by its `Position` key.
    ranks: HashMap<U256, u64>,
}

impl Pending {
    /// Reads `owner`'s pending changes of `set` from `store`, with the committed positions of the
    /// removed elements; costs a read per pending change, none per committed element.
    pub fn load<S: SlotStore>(
        store: &mut S,
        owner: Address,
        set: [u8; 6],
    ) -> Result<Self, store::Error>
    where
        S::Error: Debug + From<codec::Error>,
    {
        let delta = Indexer::delta(store, owner, set).map_err(database)?;
        let mut read = |key| store.read(owner, key).map_err(database);
        let position = |element| KeyCodec::element(Property::Position, set, element);
        let word = |value: U256| u64::try_from(value).map_err(|_| codec::Error::Invalid);
        let committed = word(read(KeyCodec::length(set))?)?;
        let mut removed = Vec::new();
        for &element in &delta.removed {
            match word(read(position(element))?)? {
                0 => {}
                at => removed.push(at),
            }
        }
        removed.sort_unstable();
        removed.dedup();
        let shifted = removed
            .iter()
            .enumerate()
            .map(|(before, &at)| at - before as u64)
            .collect();
        // An addition already among the surviving committed elements, or added before, is skipped.
        let (mut added, mut ranks) = (Vec::new(), HashMap::default());
        for &element in delta.added.iter_live() {
            let key = position(element);
            let survives = !read(key)?.is_zero() && !delta.removed.contains(&element);
            if survives || ranks.contains_key(&key) {
                continue;
            }
            ranks.insert(key, added.len() as u64);
            added.push(element);
        }
        Ok(Self {
            committed,
            removed,
            shifted,
            added,
            ranks,
        })
    }

    /// Reads the Set's slot `key` as if the pending changes were applied, `read` reading its
    /// committed slots: `Length` and the index count give the new count, `Index` the new order,
    /// `Position` the new positions, `Indexed` 1; any other slot reads as committed. Without pending
    /// changes every slot reads as committed.
    pub fn read(
        &self,
        key: U256,
        mut read: impl FnMut(U256) -> Result<U256, store::Error>,
    ) -> Result<U256, store::Error> {
        let Some((set, property, id)) = KeyCodec::decode(key) else {
            return read(key);
        };
        if self.added.is_empty() && self.removed.is_empty() {
            return read(key);
        }
        let live = self.committed.saturating_sub(self.removed.len() as u64);
        let count = live + self.added.len() as u64;
        match property {
            Property::Length => Ok(U256::from(count)),
            Property::Indexed => Ok(U256::from(1)),
            Property::Index => match u64::from_be_bytes(id[8..].try_into().unwrap()) {
                0 => Ok(U256::from(count * 32)),
                // The `at`-th surviving committed element sits past the removals before it.
                at if at <= live => {
                    let before = self.shifted.partition_point(|&shifted| shifted <= at);
                    read(KeyCodec::delta(Property::Index, set).key(at + before as u64)?)
                }
                at if at <= count => Ok(self.added[(at - live - 1) as usize]),
                _ => Ok(U256::ZERO),
            },
            Property::Position => {
                if let Some(&rank) = self.ranks.get(&key) {
                    return Ok(U256::from(live + rank + 1));
                }
                let at = u64::try_from(read(key)?).map_err(|_| codec::Error::Invalid)?;
                if at == 0 || self.removed.binary_search(&at).is_ok() {
                    return Ok(U256::ZERO);
                }
                let before = self.removed.partition_point(|&removed| removed < at);
                Ok(U256::from(at - before as u64))
            }
            _ => read(key),
        }
    }
}
