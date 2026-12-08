//! A Set's pending changes kept apart from its committed elements: loading them from its logs, and
//! reading its slots as if they were applied.

use crate::store;

use alloy_primitives::U256;

use super::property::{self, Cached, Persistent};
use super::{KeyCodec, Property};
use crate::crdt::collections::SetDelta;

/// A Set's pending changes as its slots hold them: loaded from its logs, and read over its
/// committed slots.
impl SetDelta<U256> {
    /// Reads the pending changes of `set` through `read`: its two logs, the additions keyed by
    /// their element's ID; costs a read per pending change, none per committed element.
    pub fn load(
        set: [u8; 6],
        mut read: impl FnMut(U256) -> Result<U256, store::Error>,
    ) -> Result<Self, store::Error> {
        let [added, removed] = [
            property::Pending::DeltaAdded,
            property::Pending::PendingRemovals,
        ]
        .map(|log| KeyCodec::delta(Property::Pending(log), set));
        let mut pending = SetDelta::default();
        for element in added.decode::<Vec<U256>, _>(&mut read)? {
            pending.added.insert(KeyCodec::id(element), element);
        }
        for element in removed.decode::<Vec<U256>, _>(&mut read)? {
            pending.removed.insert(element);
        }
        Ok(pending)
    }

    /// Reads the Set's slot `key` as if these changes were applied, `read` reading its committed
    /// slots: `Length` (the committed count, read through `read`) plus the additions give the span,
    /// `Index` the committed elements then the additions, `Position` 0 for a removed element (its
    /// `Removed` flag, read through `read`) and the slot + 1 for an addition, `Indexed` 1, `Holes`
    /// the levels below's plus these removals; any other slot reads as committed. Without pending
    /// changes every slot reads as committed.
    pub fn read(
        &self,
        key: U256,
        mut read: impl FnMut(U256) -> Result<U256, store::Error>,
    ) -> Result<U256, store::Error> {
        let Some((set, property, id)) = KeyCodec::decode(key) else {
            return read(key);
        };
        if self.added.span() == 0 && self.removed.is_empty() {
            return read(key);
        }
        match property {
            Property::Persistent(Persistent::Length) => {
                Ok(read(key)? + U256::from(self.added.span()))
            }
            Property::Cached(Cached::Indexed) => Ok(U256::from(1)),
            Property::Cached(Cached::Holes) => Ok(read(key)? + U256::from(self.removed.len())),
            Property::Cached(Cached::Index) => {
                let committed = read(KeyCodec::length(set))?;
                match u64::from_be_bytes(id[8..].try_into().unwrap()) {
                    0 => Ok((committed + U256::from(self.added.span())) * U256::from(32)),
                    at if U256::from(at) <= committed => read(key),
                    // Past the committed slots, so the committed count fits in a u64.
                    at => Ok(self
                        .added
                        .get_at(at - committed.to::<u64>() - 1)
                        .copied()
                        .unwrap_or_default()),
                }
            }
            Property::Cached(Cached::Position) => {
                let removed =
                    KeyCodec::encode(set, Property::Pending(property::Pending::Removed), id);
                if !read(removed)?.is_zero() {
                    return Ok(U256::ZERO);
                }
                match self.added.index_of(&id) {
                    Some(slot) => Ok(read(KeyCodec::length(set))? + U256::from(slot + 1)),
                    None => read(key),
                }
            }
            _ => read(key),
        }
    }
}
