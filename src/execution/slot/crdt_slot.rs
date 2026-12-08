//! Routes the CRDT slots of EVM states to their namespaces' appliers.

use crate::common::codec;
use crate::store;
use std::fmt::Debug;

use alloy_evm::revm::DatabaseRef;
use alloy_evm::revm::state::{EvmState, EvmStorage};
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, U256};

use super::{DeltaMerger, FormatConverter, scalar, set};
use crate::crdt;
use crate::execution::StateDb;
use crate::execution::evm::state::store::OverlayWrite;
use crate::execution::workload::ID;
use crate::store::{Foldable, SlotStore};

/// CRDT changes of accepted states, per owner and namespace, waiting to be applied once.
#[derive(Debug, Default)]
pub struct CrdtSlot {
    sets: HashMap<Address, set::Delta>,
    scalars: HashMap<Address, scalar::Delta>,
}

/// Collects the CRDT slots of accepted states and writes them once.
impl CrdtSlot {
    /// Writes the collected deltas into `db`'s pending deltas and clears them: owners in parallel
    /// against a view of the store, then one batched write.
    pub(crate) fn apply<DB: DatabaseRef + Sync, Store: OverlayWrite>(
        &mut self,
        db: &mut StateDb<DB, Store>,
    ) -> Result<(), store::Error> {
        crate::execution::evm::state::apply_crdt(db, self)
    }

    /// Writes one owner's Set and scalar deltas into the pending deltas in `store`.
    pub(crate) fn apply_owner<S: SlotStore>(
        store: &mut S,
        owner: Address,
        sets: Option<set::Delta>,
        scalars: Option<scalar::Delta>,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug,
    {
        if let Some(delta) = sets {
            set::Applier::merge_into(store, owner, delta)?;
        }
        if let Some(delta) = scalars {
            scalar::Applier::merge_into(store, owner, delta)?;
        }
        Ok(())
    }

    /// Writes the CRDT slots of `incoming` alone into `db`'s pending deltas; returns the plain
    /// slots.
    pub(crate) fn merge_and_apply<DB: DatabaseRef + Sync, Store: OverlayWrite>(
        db: &mut StateDb<DB, Store>,
        incoming: EvmState,
    ) -> Result<EvmState, store::Error> {
        let mut crdt = Self::default();
        let native = crdt.merge_delta_from(ID::default(), incoming)?;
        crdt.apply(db)?;
        Ok(native)
    }

    /// Moves each account's slots selected by `belongs` out of `incoming`, for a CRDT applier.
    pub(crate) fn take_if(
        incoming: &mut EvmState,
        belongs: impl Fn(U256) -> bool,
    ) -> Vec<(Address, EvmStorage)> {
        incoming
            .iter_mut()
            .filter_map(|(&owner, account)| {
                let mut slots = EvmStorage::default();
                account.storage.retain(|&key, slot| {
                    if !belongs(key) {
                        return true;
                    }
                    slots.insert(key, slot.clone());
                    false
                });
                (!slots.is_empty()).then_some((owner, slots))
            })
            .collect()
    }
}

/// Folds the Set and scalar slots at the persistent stores, each namespace converted by its own
/// type.
impl Foldable for CrdtSlot {
    /// One owner's Set and scalar deltas.
    type Delta = (Option<set::Delta>, Option<scalar::Delta>);

    /// Whether `key` is a CRDT slot.
    fn folds(key: U256) -> bool {
        crdt::KeyCodec::decode(key).is_some()
    }

    /// Moves the Set and scalar slots out of `incoming` into the collected deltas, tagged with
    /// `id`; returns `incoming` with only the plain slots left.
    fn merge_delta_from(
        &mut self,
        id: ID,
        mut incoming: EvmState,
    ) -> Result<EvmState, codec::Error> {
        for (owner, slots) in
            Self::take_if(&mut incoming, |key| set::KeyCodec::decode(key).is_some())
        {
            set::Applier::merge_from(self.sets.entry(owner).or_default(), id, &slots)?;
        }
        for (owner, slots) in
            Self::take_if(&mut incoming, |key| scalar::KeyCodec::decode(key).is_some())
        {
            scalar::Applier::merge_from(self.scalars.entry(owner).or_default(), id, &slots)?;
        }
        Ok(incoming)
    }

    /// Takes the collected deltas, grouped by owner, and clears them.
    fn drain(&mut self) -> Vec<(Address, Self::Delta)> {
        let mut owners = HashMap::<Address, Self::Delta>::default();
        for (owner, delta) in self.sets.drain() {
            owners.entry(owner).or_default().0 = Some(delta);
        }
        for (owner, delta) in self.scalars.drain() {
            owners.entry(owner).or_default().1 = Some(delta);
        }
        owners.into_iter().collect()
    }

    /// Applies one owner's Set and scalar deltas to its committed values in `store` and returns
    /// the changed ones in the compact format.
    fn compact<S: SlotStore>(
        store: &mut S,
        owner: Address,
        (sets, scalars): Self::Delta,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug,
    {
        let mut compacted = EvmStorage::default();
        if let Some(delta) = sets {
            compacted.extend(set::Converter::compact(store, owner, delta)?);
        }
        if let Some(delta) = scalars {
            compacted.extend(scalar::Converter::compact(store, owner, delta)?);
        }
        Ok(compacted)
    }

    /// Applies one owner's Set and scalar deltas to its committed values in `store` and returns
    /// the changed ones in the indexed format.
    fn reindex<S: SlotStore>(
        store: &mut S,
        owner: Address,
        (sets, scalars): Self::Delta,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug,
    {
        let mut reindexed = EvmStorage::default();
        if let Some(delta) = sets {
            reindexed.extend(set::Converter::reindex(store, owner, delta)?);
        }
        if let Some(delta) = scalars {
            reindexed.extend(scalar::Converter::reindex(store, owner, delta)?);
        }
        Ok(reindexed)
    }
}
