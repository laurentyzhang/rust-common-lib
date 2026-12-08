//! The scalar: maps a CRDT scalar to its owner's storage slots and encodes its pending deltas.

use crate::crdt::codecs::abi::{self, Codec as _};
use alloy_primitives::{Address, U256};

use super::{KeyCodec, Property};
use crate::crdt;
use crate::crdt::state::DeltaOp;
use crate::execution::{CallHookError, Recorder, key::Key};
use crate::store::SlotStore;

/// A scalar CRDT kept in its owner's storage slots: holds the five slot keys of one instance,
/// rather than their stored values; the owner address is supplied separately when accessing
/// storage. The helpers around it serve it:
/// - [`KeyCodec`], [`Flag`](super::Flag) and [`Property`]: where each field of a scalar lives in
///   the slots, and what the scalar holds.
/// - [`Kind`](super::Kind): the namespaces a scalar can be in.
/// - [`Applier`](super::Applier) and [`Delta`](super::Delta): merge accepted states' PosDelta and
///   NegDelta changes, for the committer.
/// - [`Converter`](super::Converter): folds the PosDelta and NegDelta into the Value at the
///   persistent store, which keeps only Min, Max and Value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scalar {
    pub min: U256,
    pub max: U256,
    pub value: U256,
    pub pos_delta: U256,
    pub neg_delta: U256,
}

// Construct a slot layout and transfer whole scalar states through a backend.
impl Scalar {
    /// Derives all five field keys while preserving the instance key and prefix.
    /// The caller must validate the input key before calling this constructor.
    pub fn new(key: U256) -> Self {
        Self {
            min: KeyCodec::with_property(key, Property::Min as u8),
            max: KeyCodec::with_property(key, Property::Max as u8),
            value: KeyCodec::with_property(key, Property::Value as u8),
            pos_delta: KeyCodec::with_property(key, Property::PosDelta as u8),
            neg_delta: KeyCodec::with_property(key, Property::NegDelta as u8),
        }
    }

    /// Reads all five fields and reconstructs the scalar's net pending operation.
    /// Returns the scalar and a copy of this layout without applying the delta.
    pub fn load<T, S>(
        &self,
        storage: &mut S,
        owner: Address,
    ) -> Result<(crdt::Scalar<T>, Self), CallHookError>
    where
        T: abi::Codec,
        T::Magnitude: abi::Codec,
        S: SlotStore,
        S::Error: std::fmt::Display,
    {
        // Read all five scalar fields from storage into a temporary array.
        let mut fields = [U256::ZERO; 5];
        for (slot, value) in [
            self.min,
            self.max,
            self.value,
            self.pos_delta,
            self.neg_delta,
        ]
        .into_iter()
        .zip(&mut fields)
        {
            *value = storage
                .read(owner, slot)
                .map_err(|error| CallHookError::Handler(error.to_string()))?;
        }

        let [min, max, value, pos_delta, neg_delta] = fields;

        let decode_value = |word| {
            T::from_word(word)
                .ok_or_else(|| CallHookError::Handler("scalar value out of range".into()))
        };

        let magnitude = |word| {
            T::Magnitude::from_word(word)
                .ok_or_else(|| CallHookError::Handler("scalar delta out of range".into()))
        };

        let delta = match pos_delta.cmp(&neg_delta) {
            std::cmp::Ordering::Greater => Some(DeltaOp::Add(magnitude(pos_delta - neg_delta)?)),
            std::cmp::Ordering::Less => Some(DeltaOp::Sub(magnitude(neg_delta - pos_delta)?)),
            std::cmp::Ordering::Equal => None,
        };

        let state = crdt::Scalar {
            min: decode_value(min)?,
            max: decode_value(max)?,
            value: decode_value(value)?,
            delta,
        };
        Ok((state, *self))
    }

    /// Writes bounds, base value, and separate positive and negative delta magnitudes.
    /// Checks pending arithmetic before writing and leaves the supplied scalar unchanged.
    pub fn store<T, S>(
        &self,
        storage: &mut S,
        owner: Address,
        state: &crdt::Scalar<T>,
        recorder: &mut Recorder,
    ) -> Result<(), CallHookError>
    where
        T: abi::Codec,
        T::Magnitude: abi::Codec,
        S: SlotStore,
        S::Error: std::fmt::Display,
    {
        let (pos_delta, neg_delta) = match state.delta {
            Some(delta) => {
                T::checked_apply(state.value, &delta)
                    .ok_or_else(|| CallHookError::Handler("invalid scalar delta".into()))?;
                match delta {
                    DeltaOp::Add(magnitude) => (magnitude.to_word(), U256::ZERO),
                    DeltaOp::Sub(magnitude) => (U256::ZERO, magnitude.to_word()),
                }
            }
            None => (U256::ZERO, U256::ZERO),
        };

        for (slot, value) in [
            (self.min, state.min.to_word()),
            (self.max, state.max.to_word()),
            (self.value, state.value.to_word()),
            (self.pos_delta, pos_delta), // Still need them, not the final storage.
            (self.neg_delta, neg_delta),
        ] {
            let key = Key::Storage(owner, slot);
            recorder.log_write(key);

            storage
                .write(owner, slot, value)
                .map_err(|error| CallHookError::Handler(error.to_string()))?;
        }
        Ok(())
    }
}
