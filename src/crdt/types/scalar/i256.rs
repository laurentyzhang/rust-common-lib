use super::Type;
use crate::crdt;
use crate::crdt::state::{DeltaOp, NumericError};
use alloy_primitives::{I256, U256};

impl Type for I256 {
    type Magnitude = U256;

    const ZERO: Self = I256::ZERO;
    const MIN: Self = I256::MIN;
    const MAX: Self = I256::MAX;

    fn checked_apply(value: Self, operation: &DeltaOp<Self::Magnitude>) -> Option<Self> {
        let sign = U256::from(1) << 255;
        let ordered: U256 = value.into_raw() ^ sign;
        let projected = match operation {
            DeltaOp::Add(delta) => ordered.checked_add(*delta)?,
            DeltaOp::Sub(delta) => ordered.checked_sub(*delta)?,
        };
        Some(I256::from_raw(projected ^ sign))
    }

    fn distance(larger: Self, smaller: Self) -> Self::Magnitude {
        let sign = U256::from(1) << 255;
        (larger.into_raw() ^ sign) - (smaller.into_raw() ^ sign)
    }

    fn state_error(error: NumericError) -> crdt::Error {
        crdt::Error::I256(error)
    }
}
