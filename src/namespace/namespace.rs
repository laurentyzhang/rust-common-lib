//! `Namespace`, the API an ARCO storage key belongs to.

use strum_macros::{EnumIter, FromRepr};

/// Namespace IDs in byte 5 of an ARCO storage key.
#[derive(Clone, Copy, Debug, Eq, PartialEq, EnumIter, FromRepr)]
#[repr(u8)]
pub enum Namespace {
    Set = 0x84,
    U256 = 0x85,
    I256 = 0x86,
    U64 = 0x87,
    Runtime = 0xa0,
    Multiprocessor = 0xb0,
    Meta = 0xc0,
}
