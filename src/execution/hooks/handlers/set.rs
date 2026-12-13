use super::super::{CallInput, CallOutput, CallScheme, Gas};
use super::CallHandler;
use crate::crdt::Crdt;
use crate::crdt::collections::{IndexedSource, SetDelta};
use crate::execution::evm::Original;
use crate::execution::{CallHookError, Recorder, key::Key, set};
use alloy_evm::EvmInternals;
use alloy_primitives::U256;
use alloy_sol_types::{SolInterface, SolValue, sol};
use std::cell::RefCell;
use std::marker::PhantomData;

sol! {
    interface ISet {
        function insert(bytes32 set, uint256 element) external returns (bool);
        function remove(bytes32 set, uint256 element) external returns (bool);
        function prune(bytes32 set) external returns (bool);
        function contains(bytes32 set, uint256 element) external view returns (bool);
        function length(bytes32 set) external view returns (uint256);
        function countLive(bytes32 set) external view returns (uint256);
        function at(bytes32 set, uint256 index) external view returns (bool, uint256);
    }
}

/// Ordered U256-element sets owned by the caller, one per set key. Calls work on the storage-backed
/// Set: its committed elements plus its pending maps; `at` reads the committed elements, then the
/// pending additions, a removed element's slot reading as not found, `length` counts those slots
/// and `countLive` the live elements.
pub struct SetHandler;

impl CallHandler for SetHandler {
    /// Recognizes Set-namespace slots with a defined layout.
    fn is_valid_slot(&self, slot: U256) -> bool {
        set::KeyCodec::decode(slot).is_some()
    }

    /// Executes ISet calls on the caller's set named by the router's key (the first argument),
    /// priced like Solidity storage: each element's membership, the size (the `Members` key) and
    /// each slot are words.
    fn call(
        &self,
        key: U256,
        input: &CallInput<'_>,
        internals: &mut EvmInternals<'_>,
        recorder: &mut Recorder,
    ) -> Result<CallOutput, CallHookError> {
        let owner = input.caller;
        // Map the caller's set key to its private set ID.
        let set = set::KeyCodec::derive_key(key);
        let length = set::KeyCodec::span(set);
        let members = set::KeyCodec::members(set);
        let storage = RefCell::new(internals);
        let mut stored = set::Set::new(&storage, owner, set);
        let mut gas = Gas::new(input);
        // An element's membership word: a `Members` key of its own, holding no value.
        let word = |element| {
            let members = set::Layout::Persistent(set::layout::Persistent::Members);
            set::KeyCodec::element(members, set, element)
        };
        // Touches an element's membership word: whether it was cold, and its value at transaction
        // start.
        let member = |element| -> Result<(bool, U256), CallHookError> {
            let cold = Gas::touch(&mut storage.borrow_mut(), owner, word(element))?;
            let original = set::Set::new(Original(&storage), owner, set).contains(&element)?;
            Ok((cold, U256::from(original)))
        };
        // One element to add or remove, as an incoming delta.
        let change = |added: Vec<U256>, removed: Vec<U256>| SetDelta {
            added,
            removed,
            place_holder: PhantomData,
        };
        match ISet::ISetCalls::abi_decode_validate(input.input) {
            Ok(
                ISet::ISetCalls::insert(_) | ISet::ISetCalls::remove(_) | ISet::ISetCalls::prune(_),
            ) if input.scheme == CallScheme::StaticCall => Ok(CallOutput::reverted(0, Vec::new())),
            // Stage the change in the pending delta; returns whether it changed. Span and Members
            // are deltas for readers.
            Ok(ISet::ISetCalls::insert(call)) => {
                let (cold, original) = member(call.element)?;
                let changed = stored.add_delta(&change(vec![call.element], Vec::new()))?;
                gas.write(cold, original, U256::from(!changed), U256::ONE);
                recorder.log_delta(Key::Storage(owner, length));
                recorder.log_delta(Key::Storage(owner, members));
                Ok(gas.returned(changed.abi_encode()))
            }
            // A removal keeps the slot, so it is a delta on the element's `Removed` and on Members,
            // not on Span.
            Ok(ISet::ISetCalls::remove(call)) => {
                let (cold, original) = member(call.element)?;
                let changed = stored.add_delta(&change(Vec::new(), vec![call.element]))?;
                gas.write(cold, original, U256::from(changed), U256::ZERO);
                let removed = set::Layout::Pending(set::layout::Pending::Removed);
                let key = set::KeyCodec::element(removed, set, call.element);
                recorder.log_delta(Key::Storage(owner, key));
                recorder.log_delta(Key::Storage(owner, members));
                Ok(gas.returned(changed.abi_encode()))
            }
            // Drop the committed elements: a delta for `Span`'s and Members' readers and one removal
            // for them all. With none left it depends on nothing a parallel transaction can change.
            // Each committed element costs a cold clear, without its refund.
            Ok(ISet::ISetCalls::prune(_)) => {
                gas.clear(stored.entries.len()?);
                let pruned = stored.prune()?;
                if pruned {
                    recorder.log_delta(Key::Storage(owner, length));
                    recorder.log_delta(Key::Storage(owner, members));
                    recorder.log_delete(Key::Storage(owner, set::KeyCodec::committed(set)));
                }
                Ok(gas.returned(pruned.abi_encode()))
            }
            // Index membership plus pending flags; a pending removal wins over a pending addition.
            Ok(ISet::ISetCalls::contains(call)) => {
                gas.read(&mut storage.borrow_mut(), owner, word(call.element))?;
                let found = stored.contains(&call.element)?;
                // A prune would drop it only if it is a committed element.
                if found && stored.entries.get(&call.element)?.is_some() {
                    recorder.log_read(Key::Storage(owner, set::KeyCodec::committed(set)));
                }
                for layout in [
                    set::Layout::Pending(set::layout::Pending::Added),
                    set::Layout::Pending(set::layout::Pending::Removed),
                ] {
                    let key = set::KeyCodec::element(layout, set, call.element);
                    recorder.log_read(Key::Storage(owner, key));
                }
                Ok(gas.returned(found.abi_encode()))
            }
            // Slot count; pending logs are this transaction's own data, so only Span is recorded.
            Ok(ISet::ISetCalls::length(_)) => {
                gas.read(&mut storage.borrow_mut(), owner, members)?;
                recorder.log_read(Key::Storage(owner, length));
                let count = U256::from(stored.length()?);
                Ok(gas.returned(count.abi_encode()))
            }
            // Live element count: a read on Members, which inserts, removes and prunes change.
            Ok(ISet::ISetCalls::countLive(_)) => {
                gas.read(&mut storage.borrow_mut(), owner, members)?;
                recorder.log_read(Key::Storage(owner, members));
                let count = U256::from(stored.count_live()?);
                Ok(gas.returned(count.abi_encode()))
            }
            // The element in a slot unless removed: index order, then pending additions. A committed
            // index reads `Committed` and its element's `Removed`; any other index reads `Span`.
            // Priced as an SLOAD of the slot's word: an `Index` key of the index's hash, holding no
            // value.
            Ok(ISet::ISetCalls::at(call)) => {
                let slot = set::Layout::Cached(set::layout::Cached::Index);
                let key = set::KeyCodec::element(slot, set, call.index);
                gas.read(&mut storage.borrow_mut(), owner, key)?;
                let index = u64::try_from(call.index).ok();
                let committed = stored.entries.len()?;
                match index.filter(|&index| index < committed) {
                    Some(index) => {
                        recorder.log_read(Key::Storage(owner, set::KeyCodec::committed(set)));
                        if let Some(element) = stored.entries.get_at(index)? {
                            let removed = set::Layout::Pending(set::layout::Pending::Removed);
                            let key = set::KeyCodec::element(removed, set, element);
                            recorder.log_read(Key::Storage(owner, key));
                        }
                    }
                    None => recorder.log_read(Key::Storage(owner, length)),
                }
                let element = match index {
                    Some(index) => stored.get_at(index)?,
                    None => None,
                };
                Ok(gas
                    .returned((element.is_some(), element.unwrap_or_default()).abi_encode_params()))
            }
            Err(_) => Ok(CallOutput::reverted(0, Vec::new())),
        }
    }
}
