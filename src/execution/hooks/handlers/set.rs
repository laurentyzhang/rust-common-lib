use super::super::{CallInput, CallOutput, CallScheme};
use super::CallHandler;
use crate::crdt::Crdt;
use crate::crdt::collections::SetDelta;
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
    /// Recognizes Set-namespace slots with a defined property.
    fn is_valid_slot(&self, slot: U256) -> bool {
        set::KeyCodec::decode(slot).is_some()
    }

    /// Executes ISet calls on the caller's set named by the router's key (the first argument).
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
        let length = set::KeyCodec::length(set);
        let storage = RefCell::new(internals);
        let mut stored = set::Set::new(&storage, owner, set);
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
            // Stage the change in the pending delta; returns whether it changed. Length is a delta for readers.
            Ok(ISet::ISetCalls::insert(call)) => {
                let changed = stored.add_delta(&change(vec![call.element], Vec::new()))?;
                recorder.log_delta(Key::Storage(owner, length));
                Ok(CallOutput::returned(0, changed.abi_encode()))
            }
            Ok(ISet::ISetCalls::remove(call)) => {
                let changed = stored.add_delta(&change(Vec::new(), vec![call.element]))?;
                recorder.log_delta(Key::Storage(owner, length));
                Ok(CallOutput::returned(0, changed.abi_encode()))
            }
            // Drop the committed elements: a delta for `Length`'s readers and one removal for them
            // all. With none left it depends on nothing a parallel transaction can change.
            Ok(ISet::ISetCalls::prune(_)) => {
                let pruned = stored.prune()?;
                if pruned {
                    recorder.log_delta(Key::Storage(owner, length));
                    recorder.log_delete(Key::Storage(owner, set::KeyCodec::committed(set)));
                }
                Ok(CallOutput::returned(0, pruned.abi_encode()))
            }
            // Index membership plus pending flags; a pending removal wins over a pending addition.
            Ok(ISet::ISetCalls::contains(call)) => {
                let found = stored.contains(&call.element)?;
                // A prune would drop it only if it is a committed element.
                if found && stored.entries.get(&call.element)?.is_some() {
                    recorder.log_read(Key::Storage(owner, set::KeyCodec::committed(set)));
                }
                for property in [
                    set::Property::Pending(set::property::Pending::Added),
                    set::Property::Pending(set::property::Pending::Removed),
                ] {
                    let key = set::KeyCodec::element(property, set, call.element);
                    recorder.log_read(Key::Storage(owner, key));
                }
                Ok(CallOutput::returned(0, found.abi_encode()))
            }
            // Slot count; pending logs are this transaction's own data, so only Length is recorded.
            Ok(ISet::ISetCalls::length(_)) => {
                recorder.log_read(Key::Storage(owner, length));
                let count = U256::from(stored.length()?);
                Ok(CallOutput::returned(0, count.abi_encode()))
            }
            // Live element count; recorded like `length`.
            Ok(ISet::ISetCalls::countLive(_)) => {
                recorder.log_read(Key::Storage(owner, length));
                let count = U256::from(stored.count_live()?);
                Ok(CallOutput::returned(0, count.abi_encode()))
            }
            // The element in a slot unless removed: index order, then pending additions.
            Ok(ISet::ISetCalls::at(call)) => {
                recorder.log_read(Key::Storage(owner, length));
                let element = match u64::try_from(call.index) {
                    Ok(index) => stored.get_at(index)?,
                    Err(_) => None,
                };
                Ok(CallOutput::returned(
                    0,
                    (element.is_some(), element.unwrap_or_default()).abi_encode_params(),
                ))
            }
            Err(_) => Ok(CallOutput::reverted(0, Vec::new())),
        }
    }
}
