use super::Type;
use crate::crdt;
use crate::crdt::state::{DeltaOp, NumericError};
use alloy_primitives::U256 as AlloyU256;

impl Type for AlloyU256 {
    type Magnitude = AlloyU256;

    const ZERO: Self = AlloyU256::ZERO;
    const MIN: Self = AlloyU256::ZERO;
    const MAX: Self = AlloyU256::MAX;

    fn checked_apply(value: Self, operation: &DeltaOp<Self::Magnitude>) -> Option<Self> {
        match operation {
            DeltaOp::Add(delta) => value.checked_add(*delta),
            DeltaOp::Sub(delta) => value.checked_sub(*delta),
        }
    }

    fn distance(larger: Self, smaller: Self) -> Self::Magnitude {
        larger - smaller
    }

    fn state_error(error: NumericError) -> crdt::Error {
        crdt::Error::U256(error)
    }
}
