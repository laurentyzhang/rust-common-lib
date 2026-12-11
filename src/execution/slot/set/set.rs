use super::{IndexedElements, Layout};
use crate::crdt::collections::{IndexedSource, SetDelta};
use crate::crdt::{self, Crdt};
use crate::store::{self, SlotStore};
use alloy_primitives::{Address, U256};
use std::fmt::Debug;
use std::marker::PhantomData;

/// A Set of `U256` elements in its owner's storage: the committed elements and both pending maps
/// are `IndexedElements` on one store `H`.
pub struct Set<H> {
    pub(crate) entries: IndexedElements<H>,
    pub(crate) delta: Option<SetDelta<U256, IndexedElements<H>, IndexedElements<H>>>,
}

/// Compares the committed elements and the pending maps.
impl<H: SlotStore> PartialEq for Set<H>
where
    H::Error: Debug,
{
    /// Equal when both the committed elements and the pending maps are.
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries && self.delta == other.delta
    }
}

/// Reads of the committed-plus-pending view, with the pending changes in storage too.
impl<H: SlotStore> Set<H>
where
    H::Error: Debug,
{
    /// Returns Set `id` in `owner`'s storage: its committed elements and pending maps, all on `storage`.
    pub fn new(storage: H, owner: Address, id: [u8; 6]) -> Self
    where
        H: Copy,
    {
        Self {
            entries: IndexedElements::new(storage, owner, id, Layout::ENTRIES),
            delta: Some(SetDelta {
                added: IndexedElements::new(storage, owner, id, Layout::ADDED),
                removed: IndexedElements::new(storage, owner, id, Layout::REMOVED),
                place_holder: PhantomData,
            }),
        }
    }

    /// Returns the live element count, including pending additions and removals (`ISet.countLive`).
    pub fn count_live(&mut self) -> Result<u64, store::Error> {
        let committed = self.entries.len()?;
        Ok(match &mut self.delta {
            Some(delta) => committed + delta.added.len()? - delta.removed.len()?,
            None => committed,
        })
    }

    /// Returns the index span of the committed-plus-pending view, including holes (`ISet.length`).
    pub fn length(&mut self) -> Result<u64, store::Error> {
        let committed = self.entries.len()?;
        Ok(match &self.delta {
            Some(delta) => committed + delta.added.span()?,
            None => committed,
        })
    }

    /// Reads index `i` in the committed-plus-pending view: committed entries first, then pending
    /// additions. Entries pending removal read as holes (`None`).
    pub fn get_at(&mut self, i: u64) -> Result<Option<U256>, store::Error> {
        let committed = self.entries.len()?;
        let Some(delta) = &self.delta else {
            return self.entries.get_at(i);
        };
        let element = match i < committed {
            true => self.entries.get_at(i)?,
            false => delta.added.get_at(i - committed)?,
        };
        Ok(match element {
            Some(element) if delta.removed.get(&element)?.is_none() => Some(element),
            _ => None,
        })
    }

    /// Returns whether `element` is a member of the committed-plus-pending view.
    pub fn contains(&mut self, element: &U256) -> Result<bool, store::Error> {
        Ok(match &self.delta {
            Some(delta) => {
                (delta.added.get(element)?.is_some() || self.entries.get(element)?.is_some())
                    && delta.removed.get(element)?.is_none()
            }
            None => self.entries.get(element)?.is_some(),
        })
    }

    /// Drops every committed element and resets the length to the block's additions, which stay;
    /// returns whether there was any to drop. A dropped element inserted again is a new addition.
    pub fn prune(&mut self) -> Result<bool, store::Error> {
        if self.entries.span()? == 0 {
            return Ok(false);
        }
        if let Some(delta) = &mut self.delta {
            // Keep only the additions' removals, so the live count stays right.
            for element in delta.removed.elements()? {
                if delta.added.get(&element)?.is_none() {
                    delta.removed.remove(element)?;
                }
            }
        }
        self.entries.reset()?;
        Ok(true)
    }
}

/// Pending changes and commits over storage: the committed elements and the pending changes are
/// maps in one store; incoming deltas are plain lists.
impl<H: SlotStore>
    Crdt<
        IndexedElements<H>,
        SetDelta<U256, IndexedElements<H>, IndexedElements<H>>,
        SetDelta<U256, Vec<U256>, Vec<U256>>,
    > for Set<H>
where
    H::Error: Debug,
{
    type Error = store::Error;

    /// Returns the committed elements.
    fn value(&self) -> Option<&IndexedElements<H>> {
        Some(&self.entries)
    }

    /// Returns the pending maps.
    fn delta(&self) -> Option<&SetDelta<U256, IndexedElements<H>, IndexedElements<H>>> {
        self.delta.as_ref()
    }

    /// Merges additions (keeping first-insertion order) and removals into the pending maps,
    /// returning whether anything changed; fails without pending maps.
    /// Adding a committed entry or a pending addition only cancels its pending removal, which
    /// restores it in its slot; only new entries are staged for addition.
    /// Removing a committed entry or a pending addition stages it for removal; it keeps its slot.
    fn add_delta(
        &mut self,
        delta: &SetDelta<U256, Vec<U256>, Vec<U256>>,
    ) -> Result<bool, store::Error> {
        let Some(pending) = self.delta.as_mut() else {
            return Err(crdt::Error::CannotAddDeltaToMissingValue.into());
        };
        let mut changed = false;
        for &element in &delta.added {
            changed |= if self.entries.get(&element)?.is_some()
                || pending.added.get(&element)?.is_some()
            {
                pending.removed.remove(element)?.is_some()
            } else {
                pending.added.insert(element)?.is_some()
            };
        }
        for &element in &delta.removed {
            changed |= (self.entries.get(&element)?.is_some()
                || pending.added.get(&element)?.is_some())
                && pending.removed.insert(element)?.is_some();
        }
        Ok(changed)
    }

    /// Applies removals, then the additions not removed, to the entries and clears the pending
    /// maps.
    fn apply_delta(&mut self) -> Result<&Self, store::Error> {
        if let Some(delta) = self.delta.as_mut() {
            let removed = delta.removed.elements()?;
            let mut added = Vec::new();
            for element in delta.added.elements()? {
                if delta.removed.get(&element)?.is_none() {
                    added.push(element);
                }
            }
            self.entries.apply_delta(&removed, &added)?;
            // Drop holes at commit so committed indexes are always contiguous.
            self.entries.compact()?;
            delta.added.clear()?;
            delta.removed.clear()?;
        }
        Ok(self)
    }

    /// No bounds.
    fn bounds(&self) -> Option<(&IndexedElements<H>, &IndexedElements<H>)> {
        None
    }

    /// Compares the committed entries; the pending maps are ignored.
    fn equal_base(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}
