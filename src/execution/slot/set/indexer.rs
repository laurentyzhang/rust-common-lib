//! Indexed format of Sets: contract reads and writes over the index plus the pending changes.

use crate::common::codec;
use alloy_primitives::{Address, U256};

use super::{KeyCodec, Property};
use crate::collections::delta_set::DeltaSet;
use crate::crdt::types::collections::SetDelta;
use crate::store::SlotStore;

/// Reads and writes caller-owned Sets in the indexed format.
pub struct Indexer;

impl Indexer {
    /// Stages inserting `element`: an indexed element only has its pending removal cancelled;
    /// otherwise it is appended to the pending additions. Returns whether the pending delta changed.
    pub fn insert<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, S::Error>
    where
        S::Error: From<codec::Error>,
    {
        let [added, removed] = [Property::Added, Property::Removed]
            .map(|property| KeyCodec::element(property, set, element));
        if !storage.read(owner, added)?.is_zero() {
            return Ok(false);
        }

        if Self::committed(storage, owner, set, element)? {
            if storage.read(owner, removed)?.is_zero() {
                return Ok(false);
            }
            // Cancel the pending removal, rewriting the removals log from its position.
            let log = KeyCodec::delta(Property::PendingRemovals, set);
            let mut removals: Vec<U256> = log.decode(|key| storage.read(owner, key))?;
            let at = Self::removal(storage, owner, set, &removals, element)?
                .map_err(|_| codec::Error::Invalid)?;
            removals.remove(at);
            log.encode_at::<_, _, U256, _>(&removals, at, |key, word| {
                storage.write(owner, key, word)
            })?;
            storage.write(owner, removed, U256::ZERO)?;
        } else {
            // Append to the additions log; the flag records the position for later cancellation.
            let log = KeyCodec::delta(Property::DeltaAdded, set);
            let len = storage.read(owner, log.key(0)?)?;
            let at = u64::try_from(len / U256::from(32)).map_err(|_| codec::Error::Invalid)?;
            storage.write(owner, log.key(at + 1)?, element)?;
            storage.write(owner, log.key(0)?, len + U256::from(32))?;
            storage.write(owner, added, U256::from(at + 1))?;
        }
        Ok(true)
    }

    /// Stages removing `element`: a pending addition is cancelled; an indexed element joins the
    /// pending removals. Returns whether the pending delta changed.
    pub fn remove<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, S::Error>
    where
        S::Error: From<codec::Error>,
    {
        let [added, removed] = [Property::Added, Property::Removed]
            .map(|property| KeyCodec::element(property, set, element));
        let position = storage.read(owner, added)?;
        if !position.is_zero() {
            // Cancel the pending addition: zero its word and mark its position as cancelled.
            let at = u64::try_from(position - U256::from(1)).map_err(|_| codec::Error::Invalid)?;
            let log = KeyCodec::delta(Property::DeltaAdded, set);
            storage.write(owner, log.key(at + 1)?, U256::ZERO)?;

            let cancelled = KeyCodec::delta(Property::DeltaCancelled, set);
            let word = cancelled.key(at / 256 + 1)?;
            let bits = storage.read(owner, word)? | (U256::from(1) << (at % 256) as usize);
            storage.write(owner, word, bits)?;
            let len = storage
                .read(owner, cancelled.key(0)?)?
                .max(U256::from((at / 256 + 1) * 32));
            storage.write(owner, cancelled.key(0)?, len)?;
            storage.write(owner, added, U256::ZERO)?;
        } else if Self::committed(storage, owner, set, element)?
            && storage.read(owner, removed)?.is_zero()
        {
            // Insert into the removals log, ordered by index position, rewriting it from there.
            let log = KeyCodec::delta(Property::PendingRemovals, set);
            let mut removals: Vec<U256> = log.decode(|key| storage.read(owner, key))?;
            let at = match Self::removal(storage, owner, set, &removals, element)? {
                Ok(_) => return Err(codec::Error::Invalid.into()),
                Err(at) => at,
            };
            removals.insert(at, element);
            log.encode_at::<_, _, U256, _>(&removals, at, |key, word| {
                storage.write(owner, key, word)
            })?;
            storage.write(owner, removed, U256::from(1))?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// Returns whether `element` is live: pending added, or indexed without a pending removal.
    pub fn contains<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, S::Error> {
        let [added, removed] = [Property::Added, Property::Removed]
            .map(|property| KeyCodec::element(property, set, element));
        Ok(!storage.read(owner, added)?.is_zero()
            || (Self::committed(storage, owner, set, element)?
                && storage.read(owner, removed)?.is_zero()))
    }

    /// Finds where `element` is, or belongs, among `removals`, which are ordered by index position:
    /// a binary search reading each probe's Position.
    fn removal<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        removals: &[U256],
        element: U256,
    ) -> Result<Result<usize, usize>, S::Error> {
        let position = |storage: &mut S, element| {
            storage.read(owner, KeyCodec::element(Property::Position, set, element))
        };
        let target = position(storage, element)?;
        let (mut low, mut high) = (0, removals.len());
        while low < high {
            let mid = (low + high) / 2;
            match position(storage, removals[mid])?.cmp(&target) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(Ok(mid)),
            }
        }
        Ok(Err(low))
    }

    /// Returns whether `element` is in the index, i.e. in the set before the pending changes.
    fn committed<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        element: U256,
    ) -> Result<bool, S::Error> {
        let position = KeyCodec::element(Property::Position, set, element);
        Ok(!storage.read(owner, position)?.is_zero())
    }

    /// Returns the live element count: Length, minus pending removals, plus uncancelled additions.
    pub fn length<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
    ) -> Result<U256, S::Error>
    where
        S::Error: From<codec::Error>,
    {
        let committed = storage.read(owner, KeyCodec::length(set))?;
        let [added, removals, cancelled] = [
            Property::DeltaAdded,
            Property::PendingRemovals,
            Property::DeltaCancelled,
        ]
        .map(|property| KeyCodec::delta(property, set));
        let added = storage.read(owner, added.key(0)?)? / U256::from(32);
        let removals = storage.read(owner, removals.key(0)?)? / U256::from(32);

        // Count the cancelled positions in the bitmap words.
        let words = u64::try_from(storage.read(owner, cancelled.key(0)?)? / U256::from(32))
            .map_err(|_| codec::Error::Invalid)?;
        let mut holes = 0;
        for word in 1..=words {
            holes += storage.read(owner, cancelled.key(word)?)?.count_ones();
        }
        Ok(committed + added - removals - U256::from(holes))
    }

    /// Returns the live element at `index`: the index order less the pending removals, then the
    /// uncancelled pending additions; `None` past the end.
    pub fn at<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
        index: U256,
    ) -> Result<Option<U256>, S::Error>
    where
        S::Error: From<codec::Error>,
    {
        let Ok(at) = u64::try_from(index) else {
            return Ok(None);
        };
        let [entries, removals, added, cancelled] = [
            Property::Index,
            Property::PendingRemovals,
            Property::DeltaAdded,
            Property::DeltaCancelled,
        ]
        .map(|property| KeyCodec::delta(property, set));
        let count = u64::try_from(storage.read(owner, entries.key(0)?)? / U256::from(32))
            .map_err(|_| codec::Error::Invalid)?;

        // The removals are ordered by index position, and removal k leaves its position less k live
        // entries before it, which never decreases. A binary search counts the removals with at
        // most `at` live entries before them; each moves the position one entry further.
        let removed = u64::try_from(storage.read(owner, removals.key(0)?)? / U256::from(32))
            .map_err(|_| codec::Error::Invalid)?;
        let live = count.saturating_sub(removed);
        if at < live {
            let (mut low, mut high) = (0, removed);
            while low < high {
                let mid = (low + high) / 2;
                let element = storage.read(owner, removals.key(mid + 1)?)?;
                let position =
                    storage.read(owner, KeyCodec::element(Property::Position, set, element))?;
                let position = u64::try_from(position).map_err(|_| codec::Error::Invalid)?;
                match position.saturating_sub(1).saturating_sub(mid) <= at {
                    true => low = mid + 1,
                    false => high = mid,
                }
            }
            return Ok(Some(storage.read(owner, entries.key(at + low + 1)?)?));
        }

        // Past the index: whole bitmap words are skipped by their uncancelled count.
        let mut at = at - live;
        let len = u64::try_from(storage.read(owner, added.key(0)?)? / U256::from(32))
            .map_err(|_| codec::Error::Invalid)?;
        for word in 0..len.div_ceil(256) {
            let bits = storage.read(owner, cancelled.key(word + 1)?)?;
            let size = (len - word * 256).min(256);
            let uncancelled = size - bits.count_ones() as u64;
            if at >= uncancelled {
                at -= uncancelled;
                continue;
            }
            for bit in (0..size).filter(|&bit| !bits.bit(bit as usize)) {
                if at == 0 {
                    return Ok(Some(storage.read(owner, added.key(word * 256 + bit + 1)?)?));
                }
                at -= 1;
            }
        }
        Ok(None)
    }

    /// Reads the pending changes of `set` as a delta from its three logs; empty logs read as empty.
    pub fn delta<S: SlotStore>(
        storage: &mut S,
        owner: Address,
        set: [u8; 6],
    ) -> Result<SetDelta<U256>, S::Error>
    where
        S::Error: From<codec::Error>,
    {
        let [added, cancelled, removals] = [
            Property::DeltaAdded,
            Property::DeltaCancelled,
            Property::PendingRemovals,
        ]
        .map(|property| KeyCodec::delta(property, set));
        let added: Vec<U256> = added.decode(|key| storage.read(owner, key))?;
        let cancelled: Vec<U256> = cancelled.decode(|key| storage.read(owner, key))?;
        let removals: Vec<U256> = removals.decode(|key| storage.read(owner, key))?;

        let slots = added
            .into_iter()
            .enumerate()
            .map(|(i, element)| {
                let hole = cancelled.get(i / 256).is_some_and(|bits| bits.bit(i % 256));
                (!hole).then_some(element)
            })
            .collect();
        Ok(SetDelta {
            added: DeltaSet::try_from_slots(slots).ok_or(codec::Error::Invalid)?,
            removed: removals.into_iter().collect(),
        })
    }
}
