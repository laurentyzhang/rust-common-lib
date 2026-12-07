//! The fields of a scalar, each in its own slot.

/// Scalar field IDs encoded in byte 7 of a slot key.
#[derive(strum_macros::FromRepr)]
#[repr(u8)]
pub enum Property {
    Min = 0,
    Max = 1,
    Value = 2,
    PosDelta = 3,
    NegDelta = 4,
}
