use crate::crdt;
use crate::crdt::state::{DeltaOp, NumericError};

/// A value type that can be stored in a [`super::Scalar`] CRDT.
pub trait Type: Copy + std::fmt::Debug + std::fmt::Display + Ord {
    /// The unsigned magnitude carried by an arithmetic operation.
    type Magnitude: Copy + std::fmt::Debug + std::fmt::Display + Ord + Default;

    const ZERO: Self;
    const MIN: Self;
    const MAX: Self;

    fn checked_apply(value: Self, operation: &DeltaOp<Self::Magnitude>) -> Option<Self>;
    fn distance(larger: Self, smaller: Self) -> Self::Magnitude;

    fn delta_between(base: Self, projected: Self) -> DeltaOp<Self::Magnitude> {
        if projected < base {
            DeltaOp::Sub(Self::distance(base, projected))
        } else {
            DeltaOp::Add(Self::distance(projected, base))
        }
    }

    fn state_error(error: NumericError) -> crdt::Error;
}
