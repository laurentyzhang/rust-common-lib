use crate::crdt;
use crate::crdt::Crdt;
use crate::crdt::types::collections::SetDelta;
use crate::crdt::{Scalar, Set};
use crate::store;

/// The original and current states of a tracked value.
#[derive(Clone, PartialEq)]
pub struct ValueSnapshots<T0, T1> {
    pub(crate) original: T0,
    pub(crate) current: T1,
}

impl<T0: Clone, T1: Clone> ValueSnapshots<T0, T1> {
    /// Creates snapshots by cloning the original and current states.
    pub fn from_refs(original: &T0, current: &T1) -> Self {
        Self {
            original: original.clone(),
            current: current.clone(),
        }
    }
}

/// A pending update for a [`CrdtValue`]. `None` means there is no delta.
#[derive(Clone, Debug, PartialEq)]
pub enum CrdtDelta {
    I256(DeltaOp<alloy_primitives::U256>),
    U256(DeltaOp<alloy_primitives::U256>),
    U64(DeltaOp<u64>),
    U64Set(SetDelta<u64>),
    U256Set(SetDelta<alloy_primitives::U256>),
    None,
}

/// Reads a slot with the pending change applied.
impl CrdtDelta {
    /// Reads slot `index` as if this pending change were committed, `read` reading the committed
    /// slots: a U256 Value plus or minus its net delta, a Set's slot through its pending changes;
    /// any other as committed.
    pub fn read(
        &self,
        index: alloy_primitives::U256,
        mut read: impl FnMut(alloy_primitives::U256) -> Result<alloy_primitives::U256, store::Error>,
    ) -> Result<alloy_primitives::U256, store::Error> {
        match self {
            Self::U256(DeltaOp::Add(delta)) => Ok(read(index)?.wrapping_add(*delta)),
            Self::U256(DeltaOp::Sub(delta)) => Ok(read(index)?.wrapping_sub(*delta)),
            Self::U256Set(pending) => pending.read(index, read),
            _ => read(index),
        }
    }
}

/// An arithmetic operation used by numeric and set CRDT deltas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeltaOp<T> {
    Add(T),
    Sub(T),
}

/// A CRDT value whose payload may be borrowed.
#[derive(Clone, Debug, PartialEq)]
pub enum CrdtValue<'a> {
    U64Set(std::borrow::Cow<'a, Set<u64>>),
    U256Set(std::borrow::Cow<'a, Set<alloy_primitives::U256>>),
    I256(std::borrow::Cow<'a, Scalar<alloy_primitives::I256>>),
    U256(std::borrow::Cow<'a, Scalar<alloy_primitives::U256>>),
    U64(std::borrow::Cow<'a, Scalar<u64>>),
    None,
}

impl From<Set<u64>> for CrdtValue<'static> {
    fn from(value: Set<u64>) -> Self {
        Self::U64Set(std::borrow::Cow::Owned(value))
    }
}

impl<'a> CrdtValue<'a> {
    pub fn into_owned(self) -> CrdtValue<'static> {
        match self {
            Self::U64Set(value) => CrdtValue::U64Set(std::borrow::Cow::Owned(value.into_owned())),
            Self::U256Set(value) => CrdtValue::U256Set(std::borrow::Cow::Owned(value.into_owned())),
            Self::I256(value) => CrdtValue::I256(std::borrow::Cow::Owned(value.into_owned())),
            Self::U256(value) => CrdtValue::U256(std::borrow::Cow::Owned(value.into_owned())),
            Self::U64(value) => CrdtValue::U64(std::borrow::Cow::Owned(value.into_owned())),
            Self::None => CrdtValue::None,
        }
    }

    pub fn from_borrowed(value: &'a CrdtValue<'_>) -> Self {
        match value {
            Self::U64Set(value) => Self::U64Set(std::borrow::Cow::Borrowed(value.as_ref())),
            Self::U256Set(value) => Self::U256Set(std::borrow::Cow::Borrowed(value.as_ref())),
            Self::I256(value) => Self::I256(std::borrow::Cow::Borrowed(value.as_ref())),
            Self::U256(value) => Self::U256(std::borrow::Cow::Borrowed(value.as_ref())),
            Self::U64(value) => Self::U64(std::borrow::Cow::Borrowed(value.as_ref())),
            Self::None => Self::None,
        }
    }

    pub fn as_i256(&self) -> Option<alloy_primitives::I256> {
        match self {
            Self::I256(value) => value.value().copied(),
            _ => None,
        }
    }

    pub fn as_u256(&self) -> Option<alloy_primitives::U256> {
        match self {
            Self::U256(value) => value.value().copied(),
            _ => None,
        }
    }

    pub fn as_u64_set(&self) -> Option<&crate::collections::stable_index_map::StableIndexMap<u64>> {
        match self {
            Self::U64Set(value) => value.value(),
            _ => None,
        }
    }

    /// Whether both hold the same CRDT type with the same base, ignoring pending deltas.
    pub fn equal_base(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::U64Set(a), Self::U64Set(b)) => a.equal_base(b),
            (Self::U256Set(a), Self::U256Set(b)) => a.equal_base(b),
            (Self::I256(a), Self::I256(b)) => a.equal_base(b),
            (Self::U256(a), Self::U256(b)) => a.equal_base(b),
            (Self::U64(a), Self::U64(b)) => a.equal_base(b),
            (Self::None, Self::None) => true,
            _ => false,
        }
    }

    pub fn delta(&self) -> CrdtDelta {
        match self {
            Self::U64Set(value) => value
                .delta()
                .map_or(CrdtDelta::None, |delta| CrdtDelta::U64Set(delta.clone())),
            Self::U256Set(value) => value
                .delta()
                .map_or(CrdtDelta::None, |delta| CrdtDelta::U256Set(delta.clone())),
            Self::I256(value) => value
                .delta()
                .map_or(CrdtDelta::None, |delta| CrdtDelta::I256(*delta)),
            Self::U256(value) => value
                .delta()
                .map_or(CrdtDelta::None, |delta| CrdtDelta::U256(*delta)),
            Self::U64(value) => value
                .delta()
                .map_or(CrdtDelta::None, |delta| CrdtDelta::U64(*delta)),
            Self::None => CrdtDelta::None,
        }
    }

    pub fn has_delta(&self) -> bool {
        match self {
            Self::U64Set(value) => value.delta().is_some(),
            Self::U256Set(value) => value.delta().is_some(),
            Self::I256(value) => value.delta().is_some(),
            Self::U256(value) => value.delta().is_some(),
            Self::U64(value) => value.delta().is_some(),
            Self::None => false,
        }
    }

    /// Merges a matching delta into the value; returns whether the pending delta changed.
    pub fn add_delta(&mut self, delta: &CrdtDelta) -> Result<bool, crdt::Error> {
        match (self, delta) {
            (_, CrdtDelta::None) => Ok(false),
            (Self::U64Set(value), CrdtDelta::U64Set(delta)) => value.to_mut().add_delta(delta),
            (Self::U256Set(value), CrdtDelta::U256Set(delta)) => value.to_mut().add_delta(delta),
            (Self::I256(value), CrdtDelta::I256(delta)) => value.to_mut().add_delta(delta),
            (Self::U256(value), CrdtDelta::U256(delta)) => value.to_mut().add_delta(delta),
            (Self::U64(value), CrdtDelta::U64(delta)) => value.to_mut().add_delta(delta),

            _ => Err(crdt::Error::TypeMismatch),
        }
    }

    pub fn apply_delta(&mut self) -> &CrdtValue<'a> {
        match self {
            Self::U64Set(value) => {
                value.to_mut().apply_delta();
                self
            }
            Self::U256Set(value) => {
                value.to_mut().apply_delta();
                self
            }

            Self::I256(value) => {
                value.to_mut().apply_delta();
                self
            }
            Self::U256(value) => {
                value.to_mut().apply_delta();
                self
            }
            Self::U64(value) => {
                value.to_mut().apply_delta();
                self
            }
            Self::None => self,
        }
    }

    pub fn applied(&self) -> Self {
        let mut applied = self.clone();
        applied.apply_delta();
        applied
    }
}
