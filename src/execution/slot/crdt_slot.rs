//! Routes the CRDT slots of EVM states to their namespaces' appliers, and merged reads to the
//! namespaces that merge their own pending changes.

use crate::common::codec;
use crate::store;
use std::cmp::Ordering;
use std::fmt::Debug;

use alloy_evm::revm::DatabaseRef;
use alloy_evm::revm::state::{AccountInfo, Bytecode, EvmState, EvmStorage};
use alloy_primitives::map::HashMap;
use alloy_primitives::{Address, B256, U256};

use super::{ApplyDelta, FormatConverter, database, scalar, set};
use crate::crdt;
use crate::crdt::collections::SetDelta;
use crate::crdt::state::{CrdtDelta, DeltaOp};
use crate::execution::StateDb;
use crate::execution::evm::state::store::OverlayWrite;
use crate::execution::key::Key;
use crate::execution::workload::ID;
use crate::store::persistent::{CacheKey, CacheVal, Expanding, LoadConverter};
use crate::store::{PhysicalStore, SlotStore, concurrent};

/// CRDT changes of accepted states, per owner and namespace, waiting to be applied once.
#[derive(Debug, Default)]
pub struct CrdtSlot {
    sets: HashMap<Address, Vec<([u8; 6], SetDelta<U256>)>>,
    scalars: HashMap<Address, scalar::Delta>,
}

impl CrdtSlot {
    /// Moves the Set and scalar slots out of `incoming` into the collected deltas, tagged with
    /// `id`; returns `incoming` with only the plain slots left.
    pub(crate) fn merge_delta_from(
        &mut self,
        id: ID,
        mut incoming: EvmState,
    ) -> Result<EvmState, codec::Error> {
        for (owner, slots) in
            Self::take_if(&mut incoming, |key| set::KeyCodec::decode(key).is_some())
        {
            set::Applier::merge_delta_from(self.sets.entry(owner).or_default(), id, &slots)?;
        }
        for (owner, slots) in
            Self::take_if(&mut incoming, |key| scalar::KeyCodec::decode(key).is_some())
        {
            scalar::Applier::merge_delta_from(self.scalars.entry(owner).or_default(), id, &slots)?;
        }
        Ok(incoming)
    }

    /// Writes the collected deltas into `db`'s pending deltas and clears them: owners in parallel
    /// against a view of the store, then one batched write.
    pub(crate) fn apply<DB: DatabaseRef + Sync, Store: OverlayWrite>(
        &mut self,
        db: &mut StateDb<DB, Store>,
    ) -> Result<(), store::Error> {
        crate::execution::evm::state::apply_crdt(db, self)
    }

    /// Takes the collected deltas, grouped by owner, and clears them.
    pub(crate) fn drain(
        &mut self,
    ) -> Vec<(
        Address,
        Option<Vec<([u8; 6], SetDelta<U256>)>>,
        Option<scalar::Delta>,
    )> {
        let mut owners = HashMap::<
            Address,
            (
                Option<Vec<([u8; 6], SetDelta<U256>)>>,
                Option<scalar::Delta>,
            ),
        >::default();
        for (owner, delta) in self.sets.drain() {
            owners.entry(owner).or_default().0 = Some(delta);
        }
        for (owner, delta) in self.scalars.drain() {
            owners.entry(owner).or_default().1 = Some(delta);
        }
        owners
            .into_iter()
            .map(|(owner, (sets, scalars))| (owner, sets, scalars))
            .collect()
    }

    /// Writes one owner's Set and scalar deltas into the pending deltas in `store`.
    pub(crate) fn apply_owner<S: SlotStore>(
        store: &mut S,
        owner: Address,
        sets: Option<Vec<([u8; 6], SetDelta<U256>)>>,
        scalars: Option<scalar::Delta>,
    ) -> Result<(), store::Error>
    where
        S::Error: Debug,
    {
        if let Some(delta) = sets {
            set::Applier::apply(store, owner, delta)?;
        }
        if let Some(delta) = scalars {
            scalar::Applier::apply(store, owner, delta)?;
        }
        Ok(())
    }

    /// Applies one owner's Set and scalar deltas to its committed values in `store` and returns
    /// the changed ones in the compact format, each namespace converted by its own type.
    #[cfg_attr(not(feature = "mdbx"), allow(dead_code))]
    pub(crate) fn compact<S: SlotStore>(
        store: &mut S,
        owner: Address,
        sets: Option<Vec<([u8; 6], SetDelta<U256>)>>,
        scalars: Option<scalar::Delta>,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug,
    {
        let mut compacted = EvmStorage::default();
        if let Some(delta) = sets {
            compacted.extend(set::Converter::compact(store, owner, delta)?);
        }
        if let Some(delta) = scalars {
            compacted.extend(scalar::Applier::fold(store, owner, delta)?);
        }
        Ok(compacted)
    }

    /// Applies one owner's Set and scalar deltas to its committed values in `store` and returns
    /// the changed ones in the indexed format, each namespace converted by its own type.
    pub(crate) fn reindex<S: SlotStore>(
        store: &mut S,
        owner: Address,
        sets: Option<Vec<([u8; 6], SetDelta<U256>)>>,
        scalars: Option<scalar::Delta>,
    ) -> Result<EvmStorage, store::Error>
    where
        S::Error: Debug,
    {
        let mut reindexed = EvmStorage::default();
        if let Some(delta) = sets {
            reindexed.extend(set::Converter::reindex(store, owner, delta)?);
        }
        if let Some(delta) = scalars {
            reindexed.extend(scalar::Applier::fold(store, owner, delta)?);
        }
        Ok(reindexed)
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

/// Loads entries for a concurrency layer: each CRDT's pending changes, by the type that owns it.
impl<DB: PhysicalStore<CacheKey, CacheVal>> LoadConverter<DB, CacheKey, CrdtDelta> for CrdtSlot {
    /// Loads `key`: a Set's pending changes, a scalar's net pending delta (`None` when its
    /// PosDelta and NegDelta cancel); nothing for any other key.
    fn load(fallback: &DB, key: &CacheKey) -> Result<Option<CrdtDelta>, store::Error> {
        let mut reading = Expanding {
            physical_store: fallback,
            slots: HashMap::default(),
        };
        match *key {
            CacheKey::Set(owner, set) => {
                let pending = set::delta::load(&mut reading, owner, set)?;
                Ok(Some(CrdtDelta::U256Set(pending)))
            }
            CacheKey::Slot(owner, index) => {
                let pos = scalar::KeyCodec::with_property(index, scalar::Property::PosDelta as u8);
                let neg = scalar::KeyCodec::with_property(index, scalar::Property::NegDelta as u8);
                let (pos, neg) = (reading.read(owner, pos)?, reading.read(owner, neg)?);
                Ok(Some(match pos.cmp(&neg) {
                    Ordering::Greater => CrdtDelta::U256(DeltaOp::Add(pos - neg)),
                    Ordering::Less => CrdtDelta::U256(DeltaOp::Sub(neg - pos)),
                    Ordering::Equal => CrdtDelta::None,
                }))
            }
            _ => Ok(None),
        }
    }
}

/// Reads the fallback as if its CRDTs' pending changes were committed: pending slots read as zero,
/// a scalar's Value as its committed Value plus its net pending delta, and a Set's slot through
/// its pending changes, each loaded once by its type, on its first read, and shared by parallel
/// readers.
impl<DB> DatabaseRef for concurrent::Layer<DB, CrdtSlot, CacheKey, CrdtDelta>
where
    DB: DatabaseRef + PhysicalStore<CacheKey, CacheVal>,
    DB::Error: Debug,
{
    type Error = store::Error;

    /// Reads the account.
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, store::Error> {
        self.fallback().basic_ref(address).map_err(database)
    }

    /// Reads the code.
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, store::Error> {
        self.fallback()
            .code_by_hash_ref(code_hash)
            .map_err(database)
    }

    /// Reads the slot: a pending one as zero, a scalar's Value as committed plus its net pending
    /// delta, a Set's slot through the Set's pending changes, any other as is.
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, store::Error> {
        let read = |key| self.fallback().storage_ref(address, key).map_err(database);
        if crdt::KeyCodec::is_delta(&Key::Storage(address, index)) {
            return Ok(U256::ZERO);
        }
        let key = match (
            scalar::KeyCodec::decode(index),
            set::KeyCodec::decode(index),
        ) {
            (Some((_, _, property, _)), _) if property == scalar::Property::Value as u8 => {
                CacheKey::Slot(address, index)
            }
            (_, Some((set, ..))) => CacheKey::Set(address, set),
            _ => return read(index),
        };
        let merged = self.get_with(&key, |value| match value {
            CrdtDelta::U256(DeltaOp::Add(delta)) => Ok(read(index)?.wrapping_add(*delta)),
            CrdtDelta::U256(DeltaOp::Sub(delta)) => Ok(read(index)?.wrapping_sub(*delta)),
            CrdtDelta::U256Set(pending) => set::delta::read(pending, index, read),
            _ => read(index),
        })?;
        merged.unwrap_or_else(|| read(index))
    }

    /// Reads the block hash.
    fn block_hash_ref(&self, number: u64) -> Result<B256, store::Error> {
        self.fallback().block_hash_ref(number).map_err(database)
    }
}
