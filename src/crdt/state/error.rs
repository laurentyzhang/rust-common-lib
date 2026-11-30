use std::fmt::Display;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NumericError {
    InvalidBounds(String),
    LowerBound(String),
    UpperBound(String),
    Overflow(String),
    Underflow(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    I256(NumericError),
    U256(NumericError),
    U64(NumericError),
    CannotAddDeltaToMissingValue,
    TypeMismatch,
}

impl NumericError {
    pub(crate) fn invalid_bounds<T: Display>(lower: &T, upper: &T) -> Self {
        Self::InvalidBounds(format!("lower bound {lower} exceeds upper bound {upper}"))
    }

    pub(crate) fn lower_bound<T: Display>(value: &T, lower: &T, upper: &T) -> Self {
        Self::LowerBound(format!("value {value} is below bounds [{lower}, {upper}]"))
    }

    pub(crate) fn upper_bound<T: Display>(value: &T, lower: &T, upper: &T) -> Self {
        Self::UpperBound(format!("value {value} is above bounds [{lower}, {upper}]"))
    }

    pub(crate) fn overflow<V: Display, P: Display, D: Display>(
        value: &V,
        pending_delta: &P,
        delta: &D,
    ) -> Self {
        Self::Overflow(format!(
            "operation overflowed: value {value}, pending delta {pending_delta}, incoming delta {delta}"
        ))
    }

    pub(crate) fn underflow<V: Display, P: Display, D: Display>(
        value: &V,
        pending_delta: &P,
        delta: &D,
    ) -> Self {
        Self::Underflow(format!(
            "operation underflowed: value {value}, pending delta {pending_delta}, incoming delta {delta}"
        ))
    }
}
