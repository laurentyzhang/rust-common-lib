//! Commutative set CRDT.

use super::{IndexedSource, SetDelta};
use crate::collections::stable_index_map::StableIndexMap;
use crate::crdt;
use crate::crdt::crdt::Crdt;
use crate::execution::set::{KeyCodec, Layout, TwoWayHashMap};
use crate::store::{self, SlotStore};
use alloy_primitives::{Address, U256, ruint::UintTryFrom};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Debug;
use std::hash::Hash;
use std::marker::PhantomData;

/// A set's committed elements, read from `S`, plus its pending additions in `A` and removals in `R`.
#[derive(Clone, Debug, PartialEq)]
pub struct Set<T, S = StableIndexMap<T>, A = StableIndexMap<[u8; 16], T>, R = HashSet<T>>
where
    T: Eq + Hash,
{
    pub(crate) entries: S,
    pub(crate) delta: Option<SetDelta<T, A, R>>,
}

impl<T> Default for Set<T>
where
    T: Eq + Hash,
{
    fn default() -> Self {
        Self {
            entries: StableIndexMap::new(16),
            delta: None,
        }
    }
}

impl<T> Set<T>
where
    T: Eq + Hash,
{
    pub fn new() -> Result<Self, crdt::Error> {
        Ok(Self::default())
    }
}

/// Reads of the committed-plus-pending view over any committed source.
impl<T, S> Set<T, S>
where
    T: Eq + Hash,
    S: IndexedSource<T>,
{
    /// Returns the live element count, including pending additions and removals.
    pub fn len(&mut self) -> Result<u64, S::Error> {
        let committed = self.entries.len()?;
        Ok(match &self.delta {
            Some(delta) => committed + delta.added.len() - delta.removed.len() as u64,
            None => committed,
        })
    }

    /// Returns the index span of the committed-plus-pending view, including holes.
    pub fn span(&mut self) -> Result<u64, S::Error> {
        Ok(self.entries.len()? + self.delta.as_ref().map_or(0, |delta| delta.added.span()))
    }

    /// Reads index `i` in the committed-plus-pending view: committed entries first, then pending
    /// additions. Entries pending removal read as holes (`None`).
    pub fn get_at(&mut self, i: u64) -> Result<Option<T>, S::Error>
    where
        T: Ord + Clone,
    {
        let committed = self.entries.len()?;
        let Some(delta) = &self.delta else {
            return self.entries.at(i);
        };
        let element = match i < committed {
            true => self.entries.at(i)?,
            false => delta.added.get_at(i - committed).cloned(),
        };
        Ok(element.filter(|element| !delta.removed.contains(element)))
    }

    /// Returns whether `element` is a member of the committed-plus-pending view; additions are
    /// found by the element's ID.
    pub fn contains(&mut self, element: &T) -> Result<bool, S::Error>
    where
        T: Ord + Clone,
        U256: UintTryFrom<T>,
    {
        Ok(match &self.delta {
            Some(delta) => {
                (delta
                    .added
                    .get(&KeyCodec::id(U256::from(element.clone())))
                    .is_some()
                    || self.entries.position(element)?.is_some())
                    && !delta.removed.contains(element)
            }
            None => self.entries.position(element)?.is_some(),
        })
    }

    /// Orders sets by their pending change count; sets without a delta come last.
    pub fn compare(&self, other: &Self) -> Ordering {
        match (&self.delta, &other.delta) {
            (Some(left), Some(right)) => (left.added.len() + left.removed.len() as u64)
                .cmp(&(right.added.len() + right.removed.len() as u64)),
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
        }
    }
}

impl<T> Crdt<StableIndexMap<T>, SetDelta<T>> for Set<T>
where
    T: Clone + std::fmt::Debug + Eq + Hash + Ord,
    U256: UintTryFrom<T>,
{
    type Error = crdt::Error;

    fn value(&self) -> Option<&StableIndexMap<T>> {
        Some(&self.entries)
    }

    fn delta(&self) -> Option<&SetDelta<T>> {
        self.delta.as_ref()
    }

    /// Merges additions (keeping first-insertion order) and removals into the pending delta,
    /// returning whether anything changed. A call that changes nothing does not create a delta.
    /// Adding a committed entry or a pending addition only cancels its pending removal, which
    /// restores it in its slot; only new entries are staged for addition.
    /// Removing a committed entry or a pending addition stages it for removal; it keeps its slot.
    /// Additions are keyed by their element's ID.
    fn add_delta(&mut self, delta: &SetDelta<T>) -> Result<bool, crdt::Error> {
        let had_delta = self.delta.is_some();
        let pending = self.delta.get_or_insert_default();
        let mut changed = false;
        for element in delta.added.iter_live() {
            let id = KeyCodec::id(U256::from(element.clone()));
            changed |= if self.entries.get(element).is_some() || pending.added.get(&id).is_some() {
                pending.removed.remove(element)
            } else {
                pending.added.insert(id, element.clone()).is_some()
            };
        }
        for element in &delta.removed {
            let id = KeyCodec::id(U256::from(element.clone()));
            changed |= (self.entries.get(element).is_some() || pending.added.get(&id).is_some())
                && pending.removed.insert(element.clone());
        }
        if !changed && !had_delta {
            self.delta = None;
        }
        Ok(changed)
    }

    /// Applies removals, then the additions not removed, to the entries and clears the delta.
    fn apply_delta(&mut self) -> Result<&Self, crdt::Error> {
        if let Some(delta) = self.delta.take() {
            let added = delta
                .added
                .iter_live()
                .filter(|element| !delta.removed.contains(*element))
                .cloned()
                .collect::<Vec<_>>();
            let removed = delta.removed.into_iter().collect::<Vec<_>>();
            self.entries.apply_delta(&removed, &added);
            // Drop holes at commit so committed indexes are always contiguous.
            self.entries.compact();
        }
        Ok(self)
    }

    fn bounds(&self) -> Option<(&StableIndexMap<T>, &StableIndexMap<T>)> {
        None
    }

    /// Compares the committed entries; the pending delta is ignored.
    fn equal_base(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

/// Reads of the committed-plus-pending view, with the pending changes in storage too.
impl<H: SlotStore> Set<U256, TwoWayHashMap<H>, TwoWayHashMap<H>, TwoWayHashMap<H>>
where
    H::Error: Debug,
{
    /// Returns Set `id` in `owner`'s storage: its committed elements and pending maps, all on `storage`.
    pub fn over(storage: H, owner: Address, id: [u8; 6]) -> Self
    where
        H: Copy,
    {
        Self {
            entries: TwoWayHashMap::new(storage, owner, id, Layout::ENTRIES),
            delta: Some(SetDelta {
                added: TwoWayHashMap::new(storage, owner, id, Layout::ADDED),
                removed: TwoWayHashMap::new(storage, owner, id, Layout::REMOVED),
                place_holder: PhantomData,
            }),
        }
    }

    /// Returns the live element count, including pending additions and removals.
    pub fn len(&mut self) -> Result<u64, store::Error> {
        let committed = self.entries.len()?;
        Ok(match &mut self.delta {
            Some(delta) => committed + delta.added.len()? - delta.removed.len()?,
            None => committed,
        })
    }

    /// Returns the index span of the committed-plus-pending view, including holes.
    pub fn span(&mut self) -> Result<u64, store::Error> {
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
}

/// Pending changes and commits over storage: the committed elements and the pending changes are
/// maps in one store; incoming deltas are plain lists.
impl<H: SlotStore>
    Crdt<
        TwoWayHashMap<H>,
        SetDelta<U256, TwoWayHashMap<H>, TwoWayHashMap<H>>,
        SetDelta<U256, Vec<U256>, Vec<U256>>,
    > for Set<U256, TwoWayHashMap<H>, TwoWayHashMap<H>, TwoWayHashMap<H>>
where
    H::Error: Debug,
{
    type Error = store::Error;

    /// Returns the committed elements.
    fn value(&self) -> Option<&TwoWayHashMap<H>> {
        Some(&self.entries)
    }

    /// Returns the pending maps.
    fn delta(&self) -> Option<&SetDelta<U256, TwoWayHashMap<H>, TwoWayHashMap<H>>> {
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
    fn bounds(&self) -> Option<(&TwoWayHashMap<H>, &TwoWayHashMap<H>)> {
        None
    }

    /// Compares the committed entries; the pending maps are ignored.
    fn equal_base(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}
