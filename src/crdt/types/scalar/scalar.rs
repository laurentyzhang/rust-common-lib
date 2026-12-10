//! `Scalar`, a bounded numeric CRDT with one pending delta.

use super::Type;
use crate::crdt;
use crate::crdt::crdt::{CacheableCrdt, Crdt};
use crate::crdt::state::{DeltaOp, NumericError};
use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq)]
pub struct Scalar<T: Type> {
    pub(crate) value: T,
    pub(crate) delta: Option<DeltaOp<T::Magnitude>>,
    pub(crate) min: T,
    pub(crate) max: T,
}

impl<T: Type> Default for Scalar<T> {
    fn default() -> Self {
        Self {
            value: T::ZERO,
            delta: None,
            min: T::MIN,
            max: T::MAX,
        }
    }
}

impl<T: Type> Scalar<T> {
    pub fn new(lower: T, upper: T) -> Result<Self, crdt::Error> {
        Self::check_against_bounds(lower, upper, T::ZERO)?;
        Ok(Self {
            value: T::ZERO,
            delta: None,
            min: lower,
            max: upper,
        })
    }

    pub fn from_delta(delta: DeltaOp<T::Magnitude>) -> Self {
        Self {
            delta: Some(delta),
            ..Self::default()
        }
    }

    /// Initializes a value and validates its pending delta with default bounds.
    pub fn with_delta(value: T, delta: DeltaOp<T::Magnitude>) -> Result<Self, crdt::Error> {
        let mut scalar = Self {
            value,
            ..Self::default()
        };
        scalar.add_delta(&delta)?;
        Ok(scalar)
    }

    pub fn compare(&self, other: &Self) -> Ordering {
        let zero = T::Magnitude::default();
        match (&self.delta, &other.delta) {
            (Some(DeltaOp::Sub(left)), Some(DeltaOp::Sub(right))) => right.cmp(left),
            (Some(DeltaOp::Sub(left)), _) if *left != zero => Ordering::Less,
            (_, Some(DeltaOp::Sub(right))) if *right != zero => Ordering::Greater,
            (Some(DeltaOp::Add(left)), Some(DeltaOp::Add(right))) => left.cmp(right),
            (Some(DeltaOp::Add(left)), _) => left.cmp(&zero),
            (_, Some(DeltaOp::Add(right))) => zero.cmp(right),
            _ => Ordering::Equal,
        }
    }

    fn update_delta(
        &mut self,
        operation: DeltaOp<T::Magnitude>,
    ) -> Result<&DeltaOp<T::Magnitude>, crdt::Error> {
        self.delta = Some(self.try_delta(&operation)?);
        Ok(self.delta.as_ref().unwrap())
    }

    fn try_delta(
        &self,
        operation: &DeltaOp<T::Magnitude>,
    ) -> Result<DeltaOp<T::Magnitude>, crdt::Error> {
        let pending = match self.delta.as_ref() {
            Some(DeltaOp::Add(delta) | DeltaOp::Sub(delta)) => *delta,
            None => T::Magnitude::default(),
        };

        let current = match self.delta.as_ref() {
            Some(existing) => T::checked_apply(self.value, existing)
                .ok_or_else(|| Self::arithmetic_error(&self.value, &pending, existing))?,
            None => self.value,
        };

        let projected = T::checked_apply(current, operation)
            .ok_or_else(|| Self::arithmetic_error(&self.value, &pending, operation))?;

        Self::check_against_bounds(self.min, self.max, projected)?;
        Ok(T::delta_between(self.value, projected))
    }

    fn arithmetic_error(
        value: &T,
        pending: &T::Magnitude,
        operation: &DeltaOp<T::Magnitude>,
    ) -> crdt::Error {
        let error = match operation {
            DeltaOp::Add(delta) => NumericError::overflow(value, pending, delta),
            DeltaOp::Sub(delta) => NumericError::underflow(value, pending, delta),
        };
        T::state_error(error)
    }

    fn check_against_bounds(lower: T, upper: T, value: T) -> Result<(), crdt::Error> {
        if lower > upper {
            return Err(T::state_error(NumericError::invalid_bounds(&lower, &upper)));
        }
        if value < lower {
            return Err(T::state_error(NumericError::lower_bound(
                &value, &lower, &upper,
            )));
        }
        if value > upper {
            return Err(T::state_error(NumericError::upper_bound(
                &value, &lower, &upper,
            )));
        }
        Ok(())
    }
}

impl<T: Type> Crdt<T, DeltaOp<T::Magnitude>> for Scalar<T> {
    type Error = crdt::Error;

    fn value(&self) -> Option<&T> {
        Some(&self.value)
    }

    fn delta(&self) -> Option<&DeltaOp<T::Magnitude>> {
        self.delta.as_ref()
    }

    /// Validates and merges `delta` into the pending delta; returns whether the pending delta changed.
    fn add_delta(&mut self, delta: &DeltaOp<T::Magnitude>) -> Result<bool, Self::Error> {
        let previous = self.delta.clone();
        self.update_delta(delta.clone())?;
        Ok(self.delta != previous)
    }

    /// Applies the validated pending delta to the value.
    fn apply_delta(&mut self) -> Result<&Self, Self::Error> {
        if let Some(operation) = self.delta.take() {
            self.value = T::checked_apply(self.value, &operation)
                .expect("a validated scalar delta must remain applicable");
        }
        Ok(self)
    }

    fn bounds(&self) -> Option<(&T, &T)> {
        Some((&self.min, &self.max))
    }

    /// Compares the value and the bounds; the pending delta is ignored.
    fn equal_base(&self, other: &Self) -> bool {
        self.value == other.value && self.min == other.min && self.max == other.max
    }
}

impl<T: Type> CacheableCrdt<T, DeltaOp<T::Magnitude>> for Scalar<T> {
    fn cache_weight(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}
