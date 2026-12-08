//! The Set: the contract calls on a caller-owned Set, over the index plus the pending changes.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_primitives::{Address, U256};

use super::property::{Cached, Pending};
use super::{KeyCodec, Property};
use crate::store::SlotStore;

/// A caller-owned Set of `U256` elements kept in its owner's storage slots, read and written in the
/// indexed format. The helpers around it serve it:
/// - [`KeyCodec`] and [`property`](super::property): where each part of a Set lives in the slots.
/// - [`SetDelta::load`](crate::crdt::collections::SetDelta::load) and
///   [`SetDelta::read`](crate::crdt::collections::SetDelta::read) (`adapter.rs`): a Set's pending
///   changes, loaded from its logs, which the concurrency layer reads its slots through.
/// - [`Applier`](super::Applier) and [`Delta`](super::Delta): merge accepted states' changes into
///   the shared pending changes, for the committer.
/// - [`Converter`](super::Converter): converts between the compact format (a linked list) and the
///   indexed format, and applies the pending changes at the persistent store.
pub struct Set;

/// The contract calls on a Set, over the index and the pending changes.
impl Set {
    /// Stages inserting `element`: a removed one is restored in its slot, the last removal moving
    /// into its place in the removals log; an absent one is appended to the additions. Returns
    /// whether the pending changes changed.
    pub fn insert<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, store::Error>
    where
        S::Error: Debug,
    {
        let [added, removed] = [
            Property::Pending(Pending::Added),
            Property::Pending(Pending::Removed),
        ]
        .map(|property| KeyCodec::element(property, set, element));
        let at = storage
            .read(owner, removed)
            .map_err(store::Error::database)?;
        if !at.is_zero() {
            let at = u64::try_from(at).map_err(|_| codec::Error::Invalid)?;
            let log = KeyCodec::delta(Property::Pending(Pending::PendingRemovals), set);
            let len = storage
                .read(owner, log.key(0)?)
                .map_err(store::Error::database)?;
            let last = u64::try_from(len / U256::from(32)).map_err(|_| codec::Error::Invalid)?;
            if at != last {
                let moved = storage
                    .read(owner, log.key(last)?)
                    .map_err(store::Error::database)?;
                storage
                    .write(owner, log.key(at)?, moved)
                    .map_err(store::Error::database)?;
                let flag = KeyCodec::element(Property::Pending(Pending::Removed), set, moved);
                storage
                    .write(owner, flag, U256::from(at))
                    .map_err(store::Error::database)?;
            }
            storage
                .write(owner, log.key(last)?, U256::ZERO)
                .map_err(store::Error::database)?;
            storage
                .write(owner, log.key(0)?, len - U256::from(32))
                .map_err(store::Error::database)?;
            storage
                .write(owner, removed, U256::ZERO)
                .map_err(store::Error::database)?;
            return Ok(true);
        }
        if !storage
            .read(owner, added)
            .map_err(store::Error::database)?
            .is_zero()
            || Self::committed(storage, owner, set, element)?
        {
            return Ok(false);
        }

        // Append to the additions log; the flag records the position.
        let log = KeyCodec::delta(Property::Pending(Pending::DeltaAdded), set);
        let len = storage
            .read(owner, log.key(0)?)
            .map_err(store::Error::database)?;
        let at = u64::try_from(len / U256::from(32)).map_err(|_| codec::Error::Invalid)? + 1;
        storage
            .write(owner, log.key(at)?, element)
            .map_err(store::Error::database)?;
        storage
            .write(owner, log.key(0)?, len + U256::from(32))
            .map_err(store::Error::database)?;
        storage
            .write(owner, added, U256::from(at))
            .map_err(store::Error::database)?;
        Ok(true)
    }

    /// Stages removing `element`, indexed or added: it joins the pending removals and keeps its
    /// slot. Returns whether the pending changes changed.
    pub fn remove<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, store::Error>
    where
        S::Error: Debug,
    {
        if !Self::contains(storage, owner, set, element)? {
            return Ok(false);
        }

        // Append to the removals log; the flag records the position.
        let log = KeyCodec::delta(Property::Pending(Pending::PendingRemovals), set);
        let len = storage
            .read(owner, log.key(0)?)
            .map_err(store::Error::database)?;
        let at = u64::try_from(len / U256::from(32)).map_err(|_| codec::Error::Invalid)? + 1;
        storage
            .write(owner, log.key(at)?, element)
            .map_err(store::Error::database)?;
        storage
            .write(owner, log.key(0)?, len + U256::from(32))
            .map_err(store::Error::database)?;
        let removed = KeyCodec::element(Property::Pending(Pending::Removed), set, element);
        storage
            .write(owner, removed, U256::from(at))
            .map_err(store::Error::database)?;
        Ok(true)
    }

    /// Returns whether `element` is live: pending added or indexed, and not pending removal.
    pub fn contains<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, store::Error>
    where
        S::Error: Debug,
    {
        let [added, removed] = [
            Property::Pending(Pending::Added),
            Property::Pending(Pending::Removed),
        ]
        .map(|property| KeyCodec::element(property, set, element));
        Ok(storage
            .read(owner, removed)
            .map_err(store::Error::database)?
            .is_zero()
            && (!storage
                .read(owner, added)
                .map_err(store::Error::database)?
                .is_zero()
                || Self::committed(storage, owner, set, element)?))
    }

    /// Returns whether `element` is in the index as read here: committed, or added by the levels
    /// above, and not removed there.
    fn committed<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, store::Error>
    where
        S::Error: Debug,
    {
        let position = KeyCodec::element(Property::Cached(Cached::Position), set, element);
        Ok(!storage
            .read(owner, position)
            .map_err(store::Error::database)?
            .is_zero())
    }

    /// Returns the Set's span: Length, then one slot per pending addition. A removed element
    /// keeps its slot until the block's commit.
    pub fn length<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
    ) -> Result<U256, store::Error>
    where
        S::Error: Debug,
    {
        let committed = storage
            .read(owner, KeyCodec::length(set))
            .map_err(store::Error::database)?;
        let added = KeyCodec::delta(Property::Pending(Pending::DeltaAdded), set);
        Ok(committed
            + storage
                .read(owner, added.key(0)?)
                .map_err(store::Error::database)?
                / U256::from(32))
    }

    /// Returns the Set's live element count: its span less the removed elements' slots, of the
    /// levels above (`Holes`) and of this one (its removals log).
    pub fn count_live<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
    ) -> Result<U256, store::Error>
    where
        S::Error: Debug,
    {
        let holes = KeyCodec::encode(set, Property::Cached(Cached::Holes), [0; 16]);
        let removals = KeyCodec::delta(Property::Pending(Pending::PendingRemovals), set);
        Ok(Self::length(storage, owner, set)?
            - storage.read(owner, holes).map_err(store::Error::database)?
            - storage
                .read(owner, removals.key(0)?)
                .map_err(store::Error::database)?
                / U256::from(32))
    }

    /// Returns the element in slot `index`, from the index then the pending additions; `None` for
    /// a removed element or past the end.
    pub fn at<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        index: U256,
    ) -> Result<Option<U256>, store::Error>
    where
        S::Error: Debug,
    {
        let Ok(at) = u64::try_from(index) else {
            return Ok(None);
        };
        let [entries, added] = [
            Property::Cached(Cached::Index),
            Property::Pending(Pending::DeltaAdded),
        ]
        .map(|property| KeyCodec::delta(property, set));
        let committed = storage
            .read(owner, KeyCodec::length(set))
            .map_err(store::Error::database)?;
        let committed = u64::try_from(committed).map_err(|_| codec::Error::Invalid)?;
        let element = if at < committed {
            storage
                .read(owner, entries.key(at + 1)?)
                .map_err(store::Error::database)?
        } else {
            let len = storage
                .read(owner, added.key(0)?)
                .map_err(store::Error::database)?;
            let len = u64::try_from(len / U256::from(32)).map_err(|_| codec::Error::Invalid)?;
            if at - committed >= len {
                return Ok(None);
            }
            storage
                .read(owner, added.key(at - committed + 1)?)
                .map_err(store::Error::database)?
        };
        // A removed element keeps its slot: removed here, or by the levels above, which leave
        // its Position empty.
        let removed = KeyCodec::element(Property::Pending(Pending::Removed), set, element);
        let live = storage
            .read(owner, removed)
            .map_err(store::Error::database)?
            .is_zero()
            && (at >= committed || Self::committed(storage, owner, set, element)?);
        Ok(live.then_some(element))
    }
}
